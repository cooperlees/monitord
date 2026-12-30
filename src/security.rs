//! # security module
//!
//! Collects per-service exposure scores by running `systemd-analyze security`.
//! No D-Bus or varlink API returns a score: the CLI reads every service's
//! properties over D-Bus and applies a check table that changes between systemd
//! releases, so it is run rather than reimplemented here.
//!
//! Scores only move when unit files do, so they are cached until PID 1 reloads
//! its units or `cache_max_age_secs` passes. The cache is kept in memory, for
//! daemon mode and library users that call `stat_collector` once per scrape,
//! and on disk, for one-shot runs from a timer.

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use int_enum::IntEnum;
use strum_macros::EnumString;
use thiserror::Error;
use tokio::sync::RwLock;
use tracing::debug;

use crate::config::SecurityConfig;
use crate::varlink_units::UnitsLoad;
use crate::MachineStats;

const CACHE_FILE_NAME: &str = "security_scores.json";

/// Limit for each `systemd-analyze` run, so a hung bus or PID 1 can't stall
/// every collector. Scoring normally takes well under a second.
const ANALYZE_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Error, Debug)]
pub enum MonitordSecurityError {
    #[error("Failed to execute systemd-analyze: {0}")]
    CommandError(String),
    #[error("systemd-analyze did not finish within {0:?}")]
    Timeout(Duration),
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

/// Everything that has to be unchanged for cached scores to be reused.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct CacheKey {
    boot_id: Option<String>,
    units_load: UnitsLoad,
    failed_checks: bool,
    allowlist: Vec<String>,
    blocklist: Vec<String>,
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct CachedScores {
    key: CacheKey,
    /// Wall clock seconds, as the disk copy outlives the process
    collected_at_secs: u64,
    stats: SecurityStats,
}

/// A static, as library users call `stat_collector` once per scrape so nothing
/// that call owns outlives a cycle.
static MEMORY_CACHE: Mutex<Option<CachedScores>> = Mutex::new(None);

impl CacheKey {
    fn new(config: &SecurityConfig, boot_id: Option<String>, units_load: UnitsLoad) -> Self {
        let sorted = |set: &HashSet<String>| {
            let mut names: Vec<String> = set.iter().cloned().collect();
            names.sort_unstable();
            names
        };
        Self {
            boot_id,
            units_load,
            failed_checks: config.failed_checks,
            allowlist: sorted(&config.allowlist),
            blocklist: sorted(&config.blocklist),
        }
    }
}

impl CachedScores {
    /// A collection time in the future means the clock was set back, so the age
    /// is unknown and the entry is not used.
    fn is_current(&self, key: &CacheKey, now_secs: u64, max_age_secs: u64) -> bool {
        self.key == *key
            && now_secs
                .checked_sub(self.collected_at_secs)
                .is_some_and(|age| age < max_age_secs)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

fn cache_file_path(cache_dir: &str) -> PathBuf {
    Path::new(cache_dir).join(CACHE_FILE_NAME)
}

async fn read_disk_cache(path: &Path) -> Option<CachedScores> {
    let content = tokio::fs::read(path)
        .await
        .map_err(|err| debug!("No security cache read from {}: {err}", path.display()))
        .ok()?;
    serde_json::from_slice(&content)
        .map_err(|err| debug!("Ignoring security cache {}: {err}", path.display()))
        .ok()
}

/// Failing to write only costs the next process a collection, so it is logged
/// and never fails the collector.
async fn write_disk_cache(path: &Path, cached: &CachedScores) {
    let result = async {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(path, serde_json::to_vec(cached)?).await
    }
    .await;
    if let Err(err) = result {
        debug!("Unable to write security cache {}: {err}", path.display());
    }
}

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

/// Whether a unit passes the allowlist and blocklist.
///
/// The INI parser lowercases both lists, so names are compared lowercased or
/// units such as `ModemManager.service` could never match.
fn is_wanted(unit: &str, config: &SecurityConfig) -> bool {
    let unit = unit.to_lowercase();
    let listed = |list: &HashSet<String>| list.iter().any(|name| name.to_lowercase() == unit);
    (config.allowlist.is_empty() || listed(&config.allowlist)) && !listed(&config.blocklist)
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

/// `Command::output()`, but killing the process once `timeout` has passed.
///
/// Not `tokio::process`, as that would add a dependency.
fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, MonitordSecurityError> {
    fn read_all(mut pipe: impl Read + Send + 'static) -> JoinHandle<std::io::Result<Vec<u8>>> {
        std::thread::spawn(move || {
            let mut content = Vec::new();
            pipe.read_to_end(&mut content).map(|_| content)
        })
    }
    fn join(reader: JoinHandle<std::io::Result<Vec<u8>>>) -> std::io::Result<Vec<u8>> {
        reader
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("output reader panicked")))
    }
    let command_error = |err: std::io::Error| MonitordSecurityError::CommandError(err.to_string());

    let deadline = Instant::now() + timeout;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(command_error)?;
    // Read while it runs: it would block forever on a full pipe otherwise
    let stdout = child.stdout.take().map(read_all);
    let stderr = child.stderr.take().map(read_all);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(command_error)? {
            break status;
        }
        if Instant::now() >= deadline {
            // Fails only if it exited just now; either way wait() reaps it
            let _ = child.kill();
            let _ = child.wait();
            return Err(MonitordSecurityError::Timeout(timeout));
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let collect = |reader: Option<_>| reader.map_or(Ok(Vec::new()), join).map_err(command_error);
    Ok(Output {
        status,
        stdout: collect(stdout)?,
        stderr: collect(stderr)?,
    })
}

fn run_analyze(args: &[&str]) -> Result<Output, MonitordSecurityError> {
    output_with_timeout(Command::new("systemd-analyze").args(args), ANALYZE_TIMEOUT)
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
        .filter(|(unit, _)| is_wanted(unit, config))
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

/// When PID 1 last loaded its units, over varlink if this cycle uses it.
///
/// Only a cache key: without it the cache still expires by age, so failing to
/// get it is not an error.
async fn units_load(
    describe: Option<crate::varlink_system::SharedDescribe>,
    dbus: &crate::DbusCell,
    dbus_timeout: u64,
) -> UnitsLoad {
    if let Some(describe) = describe {
        match describe.await {
            Ok(runtime) => return UnitsLoad::from_runtime(&runtime),
            Err(err) => debug!("No UnitsLoadTimestamp over varlink: {err:#}"),
        }
    }
    let over_dbus = async {
        let connection = crate::dbus_connection(dbus, dbus_timeout).await?;
        let manager = crate::dbus::zbus_systemd::ManagerProxy::builder(&connection)
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await?;
        anyhow::Ok(manager.units_load_timestamp().await?)
    };
    match over_dbus.await {
        Ok(0) => UnitsLoad::NeverReloaded,
        Ok(usec) => UnitsLoad::At(usec),
        Err(err) => {
            debug!("No UnitsLoadTimestamp over D-Bus: {err:#}");
            UnitsLoad::Unknown
        }
    }
}

/// Async wrapper that updates security stats when passed a locked struct
pub async fn update_security_stats(
    config: Arc<crate::config::Config>,
    describe: Option<crate::varlink_system::SharedDescribe>,
    dbus: crate::DbusCell,
    locked_machine_stats: Arc<RwLock<MachineStats>>,
) -> anyhow::Result<()> {
    let security = &config.security;
    let max_age_secs = security.cache_max_age_secs;
    let cache_path = cache_file_path(&security.cache_dir);

    // Read before scoring: a reload in between leaves a key older than its
    // scores, which costs a second collection but never serves stale ones.
    let mut key = None;
    if max_age_secs > 0 {
        let boot_id = crate::boot::get_boot_id()
            .await
            .map_err(|err| debug!("No boot id for the security cache: {err}"))
            .ok();
        let units_load = units_load(describe, &dbus, config.monitord.dbus_timeout).await;
        let wanted = CacheKey::new(security, boot_id, units_load);

        let mut cached = MEMORY_CACHE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .filter(|cached| cached.is_current(&wanted, now_secs(), max_age_secs));
        // Without a boot id a file from a previous boot can't be told apart
        if cached.is_none() && wanted.boot_id.is_some() {
            cached = read_disk_cache(&cache_path)
                .await
                .filter(|cached| cached.is_current(&wanted, now_secs(), max_age_secs));
        }
        if let Some(cached) = cached {
            debug!("Using cached security scores");
            locked_machine_stats.write().await.security_stats = Some(cached.stats.clone());
            *MEMORY_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some(cached);
            return Ok(());
        }
        key = Some(wanted);
    }

    debug!("Collecting security scores with systemd-analyze");
    let collected_at_secs = now_secs();
    let config_clone = Arc::clone(&config);
    let stats = tokio::task::spawn_blocking(move || collect_security_stats(&config_clone.security))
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
    if let Some(key) = key.filter(|_| complete) {
        let cached = CachedScores {
            key,
            collected_at_secs,
            stats,
        };
        if cached.key.boot_id.is_some() {
            write_disk_cache(&cache_path, &cached).await;
        }
        *MEMORY_CACHE.lock().unwrap_or_else(PoisonError::into_inner) = Some(cached);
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

    fn cached(key: CacheKey) -> CachedScores {
        CachedScores {
            key,
            collected_at_secs: 1000,
            stats: SecurityStats {
                analyzer_version: "261.3".to_string(),
                services: BTreeMap::from([(
                    "cron.service".to_string(),
                    ServiceSecurity {
                        exposure: 9.6,
                        predicate: SecurityPredicate::UNSAFE,
                        failed_checks: Some(BTreeMap::from([("PrivateDevices".to_string(), 0.2)])),
                    },
                )]),
            },
        }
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
    fn test_output_with_timeout() {
        // More than a pipe holds, so this hangs unless output is read as it runs
        let output = output_with_timeout(
            Command::new("sh").args(["-c", "head -c 300000 /dev/zero; echo oops >&2; exit 3"]),
            Duration::from_secs(20),
        )
        .expect("command finishes");
        assert_eq!(output.stdout.len(), 300_000);
        assert_eq!(output.stderr, b"oops\n");
        assert_eq!(output.status.code(), Some(3));

        let started = Instant::now();
        let result =
            output_with_timeout(Command::new("sleep").arg("60"), Duration::from_millis(50));
        assert!(matches!(result, Err(MonitordSecurityError::Timeout(_))));
        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn test_is_wanted_ignores_case() {
        // Lowercase, as the INI parser hands them over
        let mut config = SecurityConfig::default();
        assert!(is_wanted("ModemManager.service", &config));
        config.allowlist = HashSet::from(["modemmanager.service".to_string()]);
        assert!(is_wanted("ModemManager.service", &config));
        assert!(!is_wanted("cron.service", &config));
        config.blocklist = HashSet::from(["modemmanager.service".to_string()]);
        assert!(!is_wanted("ModemManager.service", &config));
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

    #[test]
    fn test_cache_validity() {
        let config = SecurityConfig::default();
        let key = CacheKey::new(&config, Some("boot".to_string()), UnitsLoad::At(1));
        let scores = cached(key.clone());

        assert!(scores.is_current(&key, 1000, 60));
        assert!(scores.is_current(&key, 1059, 60));
        assert!(!scores.is_current(&key, 1060, 60), "expired");
        assert!(!scores.is_current(&key, 999, 60), "clock was set back");

        let reloaded = CacheKey::new(&config, Some("boot".to_string()), UnitsLoad::At(2));
        assert!(!scores.is_current(&reloaded, 1000, 60));
        let rebooted = CacheKey::new(&config, Some("other".to_string()), UnitsLoad::At(1));
        assert!(!scores.is_current(&rebooted, 1000, 60));
        let with_checks = SecurityConfig {
            failed_checks: true,
            ..SecurityConfig::default()
        };
        let with_checks = CacheKey::new(&with_checks, Some("boot".to_string()), UnitsLoad::At(1));
        assert!(!scores.is_current(&with_checks, 1000, 60));
        let reconfigured = SecurityConfig {
            blocklist: HashSet::from(["cron.service".to_string()]),
            ..SecurityConfig::default()
        };
        let reconfigured = CacheKey::new(&reconfigured, Some("boot".to_string()), UnitsLoad::At(1));
        assert!(!scores.is_current(&reconfigured, 1000, 60));
    }

    #[tokio::test]
    async fn test_disk_cache_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache_dir = dir.path().join("monitord");
        let path = cache_file_path(cache_dir.to_str().expect("utf-8 path"));
        assert_eq!(read_disk_cache(&path).await, None);

        let scores = cached(CacheKey::new(
            &SecurityConfig::default(),
            Some("boot".to_string()),
            UnitsLoad::NeverReloaded,
        ));
        write_disk_cache(&path, &scores).await;
        assert_eq!(read_disk_cache(&path).await, Some(scores));

        std::fs::write(&path, b"{\"key\":").expect("write torn file");
        assert_eq!(read_disk_cache(&path).await, None);
    }
}
