//! # security module
//!
//! Collects per-service exposure scores by running `systemd-analyze security`.
//! No D-Bus or varlink API returns a score: the CLI reads every service's
//! properties over D-Bus and applies a check table that changes between systemd
//! releases, so it is run rather than reimplemented here.
//!
//! Scores only move when unit files do, so they are cached until PID 1 reloads
//! its units or `cache_max_age_secs` passes.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Output;
use std::sync::Arc;

use int_enum::IntEnum;
use strum_macros::EnumString;
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::debug;

use crate::config::{name_is_wanted, SecurityConfig};
use crate::reload_cache::{Location, Memory, ReloadCache, Systemd};
use crate::MachineStats;

const CACHE_FILE_NAME: &str = "security_scores.json";

#[derive(Error, Debug)]
pub enum MonitordSecurityError {
    #[error("Failed to execute systemd-analyze: {0}")]
    CommandError(String),
    #[error("systemd-analyze {args} failed ({status}): {stderr}")]
    AnalyzeFailed {
        args: String,
        status: std::process::ExitStatus,
        stderr: String,
    },
    #[error("Unable to parse systemd-analyze security output: {0}")]
    ParseError(String),
}

/// systemd's own rating of an exposure score, from best to worst.
#[allow(non_camel_case_types)]
#[derive(
    serde_repr::Serialize_repr,
    serde_repr::Deserialize_repr,
    Clone,
    Copy,
    Debug,
    Default,
    Eq,
    PartialEq,
    EnumString,
    IntEnum,
)]
#[repr(u8)]
pub enum SecurityPredicate {
    #[default]
    UNKNOWN = 0,
    PERFECT = 1,
    SAFE = 2,
    OK = 3,
    MEDIUM = 4,
    EXPOSED = 5,
    UNSAFE = 6,
    DANGEROUS = 7,
}

/// The security assessment of one service
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
pub struct ServiceSecurity {
    /// Overall exposure from 0.0 (best) to 10.0 (worst)
    pub exposure: f64,
    /// systemd's rating of that score
    pub predicate: SecurityPredicate,
    /// Checks the service fails, by systemd's `json_field` name, with what each
    /// adds to the exposure. `None` unless `[security] failed_checks = true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_checks: Option<BTreeMap<String, f64>>,
}

/// Exposure scores of every loaded long-running service
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
pub struct SecurityStats {
    /// Version of the `systemd-analyze` that did the scoring. Check tables
    /// differ between releases, and the binary may not match the running PID 1.
    pub analyzer_version: String,
    /// Assessments keyed by service name
    pub services: BTreeMap<String, ServiceSecurity>,
}

/// One row of the summary table. `exposure` is a string such as "9.6".
#[derive(serde::Deserialize)]
struct SummaryRow {
    unit: String,
    exposure: String,
    predicate: String,
}

/// One row of the per-check table. `set` is null for checks that don't apply.
#[derive(serde::Deserialize)]
struct CheckRow {
    set: Option<bool>,
    json_field: String,
    exposure: Option<String>,
}

/// Settings the scores depend on, besides the units themselves.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct CacheConfig {
    failed_checks: bool,
    allowlist: BTreeSet<String>,
    blocklist: BTreeSet<String>,
}

static MEMORY_CACHE: Memory<CacheConfig, SecurityStats> = Memory::new(None);

fn parse_exposure(exposure: &str) -> Result<f64, MonitordSecurityError> {
    exposure
        .parse()
        .ok()
        .filter(|value| (0.0..=10.0).contains(value))
        .ok_or_else(|| MonitordSecurityError::ParseError(format!("bad exposure {exposure:?}")))
}

fn parse_summary(
    rows: Vec<SummaryRow>,
) -> Result<Vec<(String, ServiceSecurity)>, MonitordSecurityError> {
    rows.into_iter()
        .map(|row| {
            Ok((
                row.unit,
                ServiceSecurity {
                    exposure: parse_exposure(&row.exposure)?,
                    predicate: row.predicate.parse().unwrap_or_default(),
                    failed_checks: None,
                },
            ))
        })
        .collect()
}

fn parse_failed_checks(
    rows: serde_json::Value,
) -> Result<BTreeMap<String, f64>, MonitordSecurityError> {
    let rows: Vec<CheckRow> = serde_json::from_value(rows)
        .map_err(|err| MonitordSecurityError::ParseError(err.to_string()))?;
    rows.into_iter()
        .filter(|row| row.set == Some(false))
        // A null exposure adds nothing to the score, so there is nothing to report
        .filter_map(|row| Some((row.json_field, row.exposure?)))
        .map(|(name, exposure)| Ok((name, parse_exposure(&exposure)?)))
        .collect()
}

/// Parse the output of `systemd-analyze security` for named units.
///
/// It prints one array of checks per unit it could load, then one summary array
/// in the same order. The summary is left out when a single unit was named, so
/// if that unit is gone there is no output at all.
fn parse_checks(
    stdout: &[u8],
    requested: &[String],
) -> Result<BTreeMap<String, BTreeMap<String, f64>>, MonitordSecurityError> {
    let mut tables = serde_json::Deserializer::from_slice(stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| MonitordSecurityError::ParseError(err.to_string()))?;
    let units: Vec<String> = match requested {
        [_] if tables.is_empty() => Vec::new(),
        [only] => vec![only.clone()],
        _ => {
            let summary: Vec<SummaryRow> = serde_json::from_value(tables.pop().unwrap_or_default())
                .map_err(|err| MonitordSecurityError::ParseError(err.to_string()))?;
            summary.into_iter().map(|row| row.unit).collect()
        }
    };
    if units.len() != tables.len() {
        return Err(MonitordSecurityError::ParseError(format!(
            "{} check tables for {} units",
            tables.len(),
            units.len()
        )));
    }
    units
        .into_iter()
        .zip(tables)
        .map(|(unit, table)| Ok((unit, parse_failed_checks(table)?)))
        .collect()
}

/// Pull `261.3-0ubuntu3` out of `systemd 261 (261.3-0ubuntu3)`.
fn parse_analyzer_version(stdout: &str) -> Option<String> {
    let line = stdout.lines().next()?;
    let version = match line.split_once('(') {
        Some((_, rest)) => rest.split(')').next()?,
        None => line.split_whitespace().nth(1)?,
    };
    Some(version.to_string())
}

fn run_analyze(args: &[&str]) -> Result<Output, MonitordSecurityError> {
    crate::analyze::run(args).map_err(|err| MonitordSecurityError::CommandError(err.to_string()))
}

fn analyze_failed(args: &str, output: &Output) -> MonitordSecurityError {
    MonitordSecurityError::AnalyzeFailed {
        args: args.to_string(),
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
    }
}

/// Score every loaded long-running service, blocking on `systemd-analyze`.
fn collect_security_stats(config: &SecurityConfig) -> Result<SecurityStats, MonitordSecurityError> {
    let version = run_analyze(&["--version"])?;
    if !version.status.success() {
        return Err(analyze_failed("--version", &version));
    }
    let analyzer_version = parse_analyzer_version(&String::from_utf8_lossy(&version.stdout))
        .ok_or_else(|| MonitordSecurityError::ParseError("no version".to_string()))?;

    const SECURITY_ARGS: [&str; 3] = ["security", "--json=short", "--no-pager"];
    let output = run_analyze(&SECURITY_ARGS)?;
    if !output.status.success() {
        return Err(analyze_failed("security", &output));
    }
    let rows: Vec<SummaryRow> = serde_json::from_slice(&output.stdout)
        .map_err(|err| MonitordSecurityError::ParseError(err.to_string()))?;
    let mut services: BTreeMap<String, ServiceSecurity> = parse_summary(rows)?
        .into_iter()
        .filter(|(unit, _)| name_is_wanted(unit, &config.allowlist, &config.blocklist))
        .collect();

    if config.failed_checks && !services.is_empty() {
        let units: Vec<String> = services.keys().cloned().collect();
        // `--` as unit names may start with a dash
        let mut args = SECURITY_ARGS.to_vec();
        args.push("--");
        args.extend(units.iter().map(String::as_str));
        // The exit status is not checked: a service that went away since the
        // first call makes it non-zero, while the others are still reported.
        let output = run_analyze(&args)?;
        let mut checks = parse_checks(&output.stdout, &units).map_err(|err| {
            debug!("Unusable per-check output: {err}");
            if output.status.success() {
                err
            } else {
                analyze_failed("security -- <units>", &output)
            }
        })?;
        for (unit, service) in &mut services {
            service.failed_checks = checks.remove(unit);
        }
    }

    Ok(SecurityStats {
        analyzer_version,
        services,
    })
}

/// Async wrapper that updates security stats when passed a locked struct
pub async fn update_security_stats(
    config: Arc<crate::config::Config>,
    describe: Option<crate::varlink_system::SharedDescribe>,
    dbus: crate::DbusCell,
    locked_machine_stats: Arc<RwLock<MachineStats>>,
) -> anyhow::Result<()> {
    let security = &config.security;
    let cache = ReloadCache::open(
        Location {
            memory: &MEMORY_CACHE,
            path: Path::new(&security.cache_dir).join(CACHE_FILE_NAME),
            max_age_secs: security.cache_max_age_secs,
        },
        CacheConfig {
            failed_checks: security.failed_checks,
            allowlist: security.allowlist.iter().cloned().collect(),
            blocklist: security.blocklist.iter().cloned().collect(),
        },
        Systemd {
            describe,
            dbus: &dbus,
            dbus_timeout: config.monitord.dbus_timeout,
        },
    )
    .await;
    if let Some(stats) = cache.get().await {
        debug!("Using cached security scores");
        locked_machine_stats.write().await.security_stats = Some(stats);
        return Ok(());
    }

    debug!("Collecting security scores with systemd-analyze");
    let config_clone = Arc::clone(&config);
    let stats =
        crate::analyze::spawn_blocking(move || collect_security_stats(&config_clone.security))
            .await
            .map_err(|err| MonitordSecurityError::CommandError(err.to_string()))??;

    locked_machine_stats.write().await.security_stats = Some(stats.clone());
    // A service that went away before its checks were read has none. Collect again
    // next time rather than keep reporting it from the cache.
    let complete = !security.failed_checks
        || stats
            .services
            .values()
            .all(|service| service.failed_checks.is_some());
    if complete {
        cache.put(stats).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CRON_CHECKS: &str = r#"[{"set":false,"name":"PrivateDevices=","json_field":"PrivateDevices","description":"d","exposure":"0.2"},{"set":null,"name":"RemoveIPC=","json_field":"RemoveIPC","description":"d","exposure":null},{"set":true,"name":"AmbientCapabilities=","json_field":"AmbientCapabilities","description":"d","exposure":null}]"#;
    const CHRONY_CHECKS: &str = r#"[{"set":false,"name":"User=/DynamicUser=","json_field":"UserOrDynamicUser","description":"d","exposure":"0.4"}]"#;
    const SUMMARY: &str = r#"[{"unit":"cron.service","exposure":"9.6","predicate":"UNSAFE","happy":"😨"},{"unit":"chrony.service","exposure":"3.7","predicate":"OK","happy":"🙂"}]"#;

    fn names(units: &[&str]) -> Vec<String> {
        units.iter().map(|unit| unit.to_string()).collect()
    }

    #[test]
    fn test_parse_summary() {
        let rows = serde_json::from_str(SUMMARY).expect("summary parses");
        let services = parse_summary(rows).expect("rows convert");
        assert_eq!(services[0].0, "cron.service");
        assert_eq!(services[0].1.exposure, 9.6);
        assert_eq!(services[0].1.predicate, SecurityPredicate::UNSAFE);
        assert_eq!(services[1].1.predicate, SecurityPredicate::OK);
    }

    #[test]
    fn test_parse_summary_unknown_predicate_and_bad_exposure() {
        let row = |exposure: &str| SummaryRow {
            unit: "a.service".to_string(),
            exposure: exposure.to_string(),
            predicate: "NEW".to_string(),
        };
        let services = parse_summary(vec![row("1.0")]).expect("unknown predicate is kept");
        assert_eq!(services[0].1.predicate, SecurityPredicate::UNKNOWN);
        for bad in ["n/a", "NaN", "inf", "-0.1", "10.1"] {
            assert!(parse_summary(vec![row(bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn test_parse_checks_only_keeps_failed() {
        let stdout = format!("{CRON_CHECKS}\n\n{CHRONY_CHECKS}\n\n{SUMMARY}\n");
        // gone.service was named but no longer exists, so it has no table
        let requested = names(&["gone.service", "cron.service", "chrony.service"]);
        assert_eq!(
            parse_checks(stdout.as_bytes(), &requested).expect("output parses"),
            BTreeMap::from([
                (
                    "cron.service".to_string(),
                    BTreeMap::from([("PrivateDevices".to_string(), 0.2)])
                ),
                (
                    "chrony.service".to_string(),
                    BTreeMap::from([("UserOrDynamicUser".to_string(), 0.4)])
                ),
            ])
        );
    }

    #[test]
    fn test_parse_checks_single_unit_has_no_summary() {
        let checks =
            parse_checks(CRON_CHECKS.as_bytes(), &names(&["cron.service"])).expect("output parses");
        assert_eq!(checks["cron.service"]["PrivateDevices"], 0.2);
    }

    #[test]
    fn test_parse_checks_rejects_mismatched_tables() {
        let requested = names(&["cron.service", "chrony.service"]);
        let one_table_short = format!("{CRON_CHECKS}\n{SUMMARY}");
        assert!(parse_checks(one_table_short.as_bytes(), &requested).is_err());
        assert!(parse_checks(b"", &requested).is_err());
    }

    #[test]
    fn test_parse_checks_all_units_gone() {
        // Observed on systemd 261: no output for one unit, an empty summary for more
        let one = parse_checks(b"", &names(&["a.service"])).expect("one gone unit");
        assert!(one.is_empty());
        let two = parse_checks(b"[]\n", &names(&["a.service", "b.service"])).expect("two gone");
        assert!(two.is_empty());
    }

    #[test]
    fn test_parse_analyzer_version() {
        assert_eq!(
            parse_analyzer_version("systemd 261 (261.3-0ubuntu3)\n+PAM +AUDIT").as_deref(),
            Some("261.3-0ubuntu3")
        );
        assert_eq!(
            parse_analyzer_version("systemd 261").as_deref(),
            Some("261")
        );
        assert_eq!(parse_analyzer_version(""), None);
    }
}
