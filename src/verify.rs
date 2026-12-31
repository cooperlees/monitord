//! # verify module
//!
//! Collects systemd unit verification errors by running `systemd-analyze verify`
//! on every loaded unit with a unit file and parsing the output. Tracks counts of
//! failing units by type.
//!
//! Checking takes 0.2s or more, so results are cached until PID 1 reloads its
//! units or `cache_max_age_secs` passes.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::RwLock;

use crate::reload_cache::{Location, Memory, ReloadCache, Systemd};
use crate::{CollectorTransport, MachineStats};

#[derive(Error, Debug)]
pub enum MonitordVerifyError {
    #[error("Failed to execute systemd-analyze: {0}")]
    CommandError(String),
    #[error("systemd-analyze verify failed without naming a unit it was asked to check: {0}")]
    Aborted(String),
    #[error("Unable to connect to D-Bus via zbus: {0:#}")]
    ZbusError(#[from] zbus::Error),
}

/// Statistics about unit verification errors, aggregated by unit type (service, slice, timer, etc.)
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct VerifyStats {
    /// Total count of units with verification failures
    pub total: u64,
    /// Failing units, and how many problems systemd-analyze reported for each.
    ///
    /// A problem in a template's file is keyed under the template's name, not
    /// one of its instances. This field must not get `#[serde(default)]`: a
    /// cache written before it existed has to fail to deserialize and be
    /// collected again, not read as a host with no failing units.
    pub failing_units: HashMap<String, u64>,
    /// Count of failing units per type (e.g., "service", "slice", "timer")
    /// Only includes types that have at least one failure
    #[serde(flatten)]
    pub by_type: HashMap<String, u64>,
}

const UNIT_TYPES: &[&str] = &[
    "automount",
    "device",
    "mount",
    "path",
    "scope",
    "service",
    "slice",
    "socket",
    "swap",
    "target",
    "timer",
];

/// Extract unit type from a unit name (e.g., "foo.service" -> "service")
fn get_unit_type(unit_name: &str) -> Option<String> {
    // Filter out obviously invalid unit names
    if unit_name.len() < 3 {
        return None;
    }

    // Check if it starts with a valid character (alphanumeric, dash, underscore, backslash for escapes)
    let first_char = unit_name.chars().next()?;
    if !first_char.is_alphanumeric() && first_char != '-' && first_char != '\\' {
        return None;
    }

    let (_, unit_type) = unit_name.rsplit_once('.')?;
    UNIT_TYPES
        .contains(&unit_type)
        .then(|| unit_type.to_string())
}

/// systemd warns about ordering cycles because all units are checked in one go,
/// `shutdown.target` and everything it stops included. They differ from run to
/// run and say nothing about the units they name.
fn is_ordering_cycle(line: &str) -> bool {
    line.contains(": Found ordering cycle")
        || line.contains("deleted to break ordering cycle")
        || line.contains("Unable to break cycle")
}

/// Parse systemd-analyze verify output to extract failing unit names and how
/// many distinct problems were reported for each
/// Output format examples:
/// - "Unit foo.service not found."
/// - "/path/to/foo.service:5: Unknown key..."
/// - "foo.service: Command ... failed..."
fn parse_verify_output(stderr: &str) -> HashMap<String, u64> {
    let mut failing_units: HashMap<String, u64> = HashMap::new();
    // systemd-analyze prints a problem in a template's file once for every
    // checked instance. It is still one problem, reported under the template's
    // name, so count each distinct line once.
    let mut seen = HashSet::new();

    for line in stderr.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Skip "Failed to prepare filename" lines - these are input errors, not unit errors
        if trimmed.contains("Failed to prepare filename") {
            continue;
        }

        if is_ordering_cycle(trimmed) {
            continue;
        }

        if !seen.insert(trimmed) {
            continue;
        }

        let mut found_in_line = false;

        // Format 1: "/path/file.service:line: message" - extract just the filename,
        // or the unit a "/path/file.service.d/drop-in.conf" belongs to
        if line.starts_with('/') {
            let path = Path::new(line.split(':').next().unwrap_or_default());
            let file_name = |path: &Path| Some(path.file_name()?.to_str()?.to_string());
            let drop_in_of = || Some(file_name(path.parent()?)?.strip_suffix(".d")?.to_string());
            if let Some(unit_name) = drop_in_of().or_else(|| file_name(path)) {
                if get_unit_type(&unit_name).is_some() {
                    *failing_units.entry(unit_name).or_insert(0) += 1;
                    found_in_line = true;
                }
            }
        }

        // Format 2: "Unit foo.service ..." or "foo.service: ..." - only if not already found from path
        if !found_in_line {
            for word in line.split_whitespace() {
                let cleaned = word.trim_end_matches(':').trim_end_matches('.');
                // Only consider it a unit name if it has a valid extension and looks reasonable
                if cleaned.contains('.')
                    && cleaned.len() > 2 // Minimum reasonable length
                    && !cleaned.contains('(') // Skip things like "foo(8)"
                    && get_unit_type(cleaned).is_some()
                {
                    *failing_units.entry(cleaned.to_string()).or_insert(0) += 1;
                    break; // Only take first unit name per line
                }
            }
        }
    }

    failing_units
}

/// Log the pre-filter enumerated unit set at debug level.
///
/// Both enumeration paths (D-Bus `ListUnits` and the varlink metrics stream)
/// call this with their full list so the integration test can diff the
/// enumerated sets without paying for a full `systemd-analyze verify` run.
/// Sorted so the line is deterministic regardless of enumeration order.
fn log_enumerated_units(all_units: &[String]) {
    let mut names: Vec<&str> = all_units.iter().map(String::as_str).collect();
    names.sort_unstable();
    tracing::debug!(
        "verify enumerated {} units: {}",
        names.len(),
        names.join(",")
    );
}

/// Filter unit names by the verify allowlist/blocklist.
///
/// Shared by the D-Bus and varlink enumeration paths so both check the same
/// set for a given config.
fn filter_unit_names(
    all_units: Vec<String>,
    allowlist: &HashSet<String>,
    blocklist: &HashSet<String>,
) -> Vec<String> {
    all_units
        .into_iter()
        .filter(|unit_name| crate::config::name_is_wanted(unit_name, allowlist, blocklist))
        .collect()
}

/// Where units that `systemd-analyze verify` can check live, highest priority
/// first (see `systemd-analyze unit-paths`).
///
/// Transient and generated units are left out: `verify` doesn't look for them,
/// so it would report every one as not found.
const UNIT_DIRS: &[&str] = &[
    "/etc/systemd/system.control",
    "/run/systemd/system.control",
    "/etc/systemd/system",
    "/etc/systemd/system.attached",
    "/run/systemd/system",
    "/run/systemd/system.attached",
    "/usr/local/lib/systemd/system",
    "/usr/lib/systemd/system",
    "/lib/systemd/system",
];

/// Unit file name to path, for every file in `dirs`. Earlier directories win.
fn find_unit_files(dirs: &[&str]) -> HashMap<String, PathBuf> {
    let mut unit_files = HashMap::new();
    for dir in dirs {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            // Most hosts don't have all of them
            Err(err) => {
                tracing::debug!("Not looking for unit files in {dir}: {err}");
                continue;
            }
        };
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                unit_files.entry(name).or_insert_with(|| entry.path());
            }
        }
    }
    unit_files
}

/// `foo@.service` for `foo@bar.service`
fn template_name(unit_name: &str) -> Option<String> {
    let (prefix, _) = unit_name.split_once('@')?;
    let (_, unit_type) = unit_name.rsplit_once('.')?;
    Some(format!("{prefix}@.{unit_type}"))
}

/// A masked unit is a link to /dev/null, or an empty file. A dangling link is
/// not masked but broken, which is for `verify` to report.
fn is_masked(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| !metadata.is_dir() && metadata.len() == 0)
}

/// Whether `systemd-analyze verify` can say anything useful about a unit.
fn is_verifiable(unit_name: &str, unit_files: &HashMap<String, PathBuf>) -> bool {
    // It takes `path:alias` arguments, so it would split the name. For an
    // unprivileged user that makes it exit before checking any unit.
    if unit_name.contains(':') {
        return false;
    }
    unit_files
        .get(unit_name)
        .or_else(|| unit_files.get(&template_name(unit_name)?))
        .is_some_and(|path| !is_masked(path))
}

/// Arguments to check the given units.
///
/// `--man=no` skips looking up every man page a unit mentions, which took 6s of
/// a 6.2s run. The `--` separator is required: unit names like `-.mount` start
/// with a dash and would otherwise be parsed as (bogus) options, making analyze
/// exit before checking anything.
fn verify_args(units_to_check: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["verify", "--man=no", "--"].map(String::from).into();
    args.extend_from_slice(units_to_check);
    args
}

/// Whether a path can be looked up at all, whatever its own mode is.
fn can_look_up(path: &Path) -> bool {
    !std::fs::metadata(path).is_err_and(|err| err.kind() == std::io::ErrorKind::PermissionDenied)
}

/// The unit a line reports as failing only because its binary is somewhere this
/// user can't look, such as `/root`. PID 1 can, so the unit may well be fine.
///
/// A binary that isn't executable gives the same message, but can be looked up.
fn unit_with_hidden_binary(line: &str, can_look_up: impl Fn(&Path) -> bool) -> Option<&str> {
    let (unit_name, rest) = line.trim().split_once(": Command ")?;
    let binary = rest.strip_suffix(" is not executable: Permission denied")?;
    (!can_look_up(Path::new(binary))).then_some(unit_name)
}

/// Count failures by type, for the checked units only.
///
/// `verify` also reports on units it loads as dependencies of those. Counting
/// them would ignore the allowlist and blocklist.
///
/// It exits non-zero both for failing units and when it gives up early, for
/// example without a writable temp dir. Only the latter names no checked unit:
/// problems in dependencies and ordering cycles don't change the exit status,
/// and the binaries of dependencies aren't checked at all.
fn count_failures(
    success: bool,
    stderr: &str,
    checked_units: &[String],
    can_look_up: impl Fn(&Path) -> bool,
) -> Result<VerifyStats, MonitordVerifyError> {
    // A problem in a template's file is reported with the template's name, and
    // counts once however many instances there are
    let checked: HashSet<String> = checked_units
        .iter()
        .flat_map(|unit_name| [Some(unit_name.clone()), template_name(unit_name)])
        .flatten()
        .collect();
    let mut hidden_binaries = false;
    let mut problems = String::new();
    for line in stderr.lines() {
        match unit_with_hidden_binary(line, &can_look_up) {
            Some(unit_name) if checked.contains(unit_name) => {
                tracing::debug!("verify can't check the binary of {unit_name}: {line}");
                hidden_binaries = true;
            }
            _ => {
                problems.push_str(line);
                problems.push('\n');
            }
        }
    }
    let mut stats = VerifyStats::default();
    for (unit_name, problem_count) in parse_verify_output(&problems) {
        if !checked.contains(&unit_name) {
            continue;
        }
        stats.total += 1;
        if let Some(unit_type) = get_unit_type(&unit_name) {
            *stats.by_type.entry(unit_type).or_insert(0) += 1;
        }
        stats.failing_units.insert(unit_name, problem_count);
    }
    if !success && stats.total == 0 && !hidden_binaries {
        return Err(MonitordVerifyError::Aborted(stderr.trim().to_string()));
    }
    Ok(stats)
}

/// Run `systemd-analyze verify` over the given units and count failures by type.
///
/// Shared by the D-Bus and varlink enumeration paths: only the source of the
/// unit list differs. All units are checked in one invocation for performance.
async fn verify_units(units: Vec<String>) -> Result<VerifyStats, MonitordVerifyError> {
    let checked = crate::analyze::spawn_blocking(move || {
        let unit_files = find_unit_files(UNIT_DIRS);
        let wanted = units.len();
        let units_to_check: Vec<String> = units
            .into_iter()
            .filter(|unit_name| is_verifiable(unit_name, &unit_files))
            .collect();
        tracing::debug!("verify checks {} of {wanted} units", units_to_check.len());
        if units_to_check.is_empty() {
            if wanted > 0 {
                tracing::warn!("verify can't check any of the {wanted} units it was asked to");
            }
            return Ok(None);
        }
        let output = crate::analyze::run(&verify_args(&units_to_check))?;
        Ok(Some((output, units_to_check)))
    })
    .await
    .map_err(|e| MonitordVerifyError::CommandError(e.to_string()))?
    .map_err(|e: std::io::Error| MonitordVerifyError::CommandError(e.to_string()))?;

    let Some((output, checked_units)) = checked else {
        return Ok(VerifyStats::default());
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    count_failures(
        output.status.success(),
        &stderr,
        &checked_units,
        can_look_up,
    )
}

/// Names of all units in the system over D-Bus
async fn list_units(connection: &zbus::Connection) -> Result<Vec<String>, MonitordVerifyError> {
    let manager_proxy = crate::dbus::zbus_systemd::ManagerProxy::builder(connection)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await?;
    let all_units = manager_proxy.list_units().await?;
    Ok(all_units.into_iter().map(|unit| unit.0).collect())
}

/// Collect verification stats for all units in the system
pub async fn get_verify_stats(
    connection: &zbus::Connection,
    allowlist: &HashSet<String>,
    blocklist: &HashSet<String>,
) -> Result<VerifyStats, MonitordVerifyError> {
    let all_units = list_units(connection).await?;
    log_enumerated_units(&all_units);
    verify_units(filter_unit_names(all_units, allowlist, blocklist)).await
}

/// Settings the result depends on, besides the units themselves.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
struct CacheConfig {
    /// `verify` checks binaries as the user it runs as
    uid: Option<u32>,
    varlink: bool,
    no_fallback: bool,
    allowlist: BTreeSet<String>,
    blocklist: BTreeSet<String>,
}

/// The transport is cached too, so `varlink_usage` stays the same on a hit.
type CachedVerify = (VerifyStats, CollectorTransport);

static MEMORY_CACHE: Memory<CacheConfig, CachedVerify> = Memory::new(None);

const CACHE_FILE_NAME: &str = "verify_stats.json";

fn current_uid() -> Option<u32> {
    std::fs::metadata("/proc/self").ok().map(|meta| meta.uid())
}

/// Async wrapper that updates verify stats when passed a locked struct
///
/// Resolves the shared D-Bus connection only on a D-Bus code path: the varlink
/// enumeration runs first and a bus-less host never connects at all.
pub async fn update_verify_stats(
    config: Arc<crate::config::Config>,
    describe: Option<crate::varlink_system::SharedDescribe>,
    dbus: crate::DbusCell,
    locked_machine_stats: Arc<RwLock<MachineStats>>,
    metrics: Option<crate::varlink_units::SharedMetrics>,
) -> anyhow::Result<()> {
    let verify = &config.verify;
    let dbus_timeout = config.monitord.dbus_timeout;
    let no_fallback = config.varlink.no_fallback;
    let cache = ReloadCache::open(
        Location {
            memory: &MEMORY_CACHE,
            path: Path::new(&verify.cache_dir).join(CACHE_FILE_NAME),
            max_age_secs: verify.cache_max_age_secs,
        },
        CacheConfig {
            uid: current_uid(),
            varlink: metrics.is_some(),
            no_fallback,
            allowlist: verify.allowlist.iter().cloned().collect(),
            blocklist: verify.blocklist.iter().cloned().collect(),
        },
        Systemd {
            describe,
            dbus: &dbus,
            dbus_timeout,
        },
    )
    .await;
    if let Some((stats, transport)) = cache.get().await {
        tracing::debug!("Using cached verify stats");
        let mut machine_stats = locked_machine_stats.write().await;
        machine_stats.varlink_usage.verify = Some(transport);
        machine_stats.verify_stats = Some(stats);
        return Ok(());
    }

    let mut over_varlink = None;
    if let Some(metrics) = metrics {
        match crate::varlink_verify::list_unit_names(metrics).await {
            Ok(all_units) => over_varlink = Some(all_units),
            Err(err) => crate::varlink_fallback::report_varlink_failure(
                no_fallback,
                "verify",
                "D-Bus",
                err,
            )?,
        }
    }
    let transport = match over_varlink {
        Some(_) => CollectorTransport::Varlink,
        None => CollectorTransport::Dbus,
    };
    locked_machine_stats.write().await.varlink_usage.verify = Some(transport);
    let verify_error =
        |err: MonitordVerifyError| anyhow::anyhow!("Error getting verify stats: {err:?}");
    let all_units = match over_varlink {
        Some(all_units) => all_units,
        None => {
            let connection = crate::dbus_connection(&dbus, dbus_timeout).await?;
            list_units(&connection).await.map_err(verify_error)?
        }
    };
    log_enumerated_units(&all_units);
    let stats = verify_units(filter_unit_names(
        all_units,
        &verify.allowlist,
        &verify.blocklist,
    ))
    .await
    .map_err(verify_error)?;

    locked_machine_stats.write().await.verify_stats = Some(stats.clone());
    cache.put((stats, transport)).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_unit_type() {
        assert_eq!(get_unit_type("foo.service"), Some("service".to_string()));
        assert_eq!(get_unit_type("bar.slice"), Some("slice".to_string()));
        assert_eq!(get_unit_type("baz.timer"), Some("timer".to_string()));
        assert_eq!(get_unit_type("test"), None);
        assert_eq!(get_unit_type("libsystemd-shared-261.so"), None);
    }

    #[test]
    fn test_filter_unit_names() {
        let all = vec![
            "Wanted.service".to_string(),
            "Blocked.service".to_string(),
            "other.timer".to_string(),
        ];

        // Empty allowlist: everything except blocklisted.
        assert_eq!(
            filter_unit_names(
                all.clone(),
                &HashSet::new(),
                &HashSet::from(["blocked.service".to_string()]),
            ),
            vec!["Wanted.service".to_string(), "other.timer".to_string()]
        );

        // Non-empty allowlist: only listed units, minus blocklisted.
        assert_eq!(
            filter_unit_names(
                all.clone(),
                &HashSet::from(["wanted.service".to_string(), "blocked.service".to_string()]),
                &HashSet::from(["blocked.service".to_string()]),
            ),
            vec!["Wanted.service".to_string()]
        );
    }

    #[test]
    fn test_verify_args_separate_flags_from_units() {
        // Units like -.mount start with a dash: without `--`, analyze parses
        // them as options and exits before checking anything.
        let args = verify_args(&["-.mount".to_string(), "foo.service".to_string()]);
        assert_eq!(args, ["verify", "--man=no", "--", "-.mount", "foo.service"]);
    }

    #[test]
    fn test_is_verifiable() {
        let root = tempfile::tempdir().expect("tempdir");
        let etc = root.path().join("etc");
        let usr = root.path().join("usr");
        for dir in [&etc, &usr] {
            std::fs::create_dir(dir).expect("create dir");
        }
        for name in [
            "a.service",
            "masked.service",
            "getty@.service",
            "a:b.service",
        ] {
            std::fs::write(usr.join(name), "[Unit]\n").expect("write unit");
        }
        // Masking in /etc wins over the file in /usr
        std::os::unix::fs::symlink("/dev/null", etc.join("masked.service")).expect("mask");
        std::fs::write(etc.join("empty.service"), "").expect("write empty unit");
        std::os::unix::fs::symlink("/nonexistent", etc.join("dangling.service")).expect("link");

        let dirs = [
            etc.to_str().expect("utf-8 path"),
            "/nonexistent",
            usr.to_str().expect("utf-8 path"),
        ];
        let unit_files = find_unit_files(&dirs);
        for name in ["a.service", "getty@tty1.service", "dangling.service"] {
            assert!(is_verifiable(name, &unit_files), "{name}");
        }
        for name in [
            "masked.service",
            "empty.service",
            "a:b.service",
            "session-1.scope",
            "other@tty1.service",
            "sys-devices-virtual-tty.device",
        ] {
            assert!(!is_verifiable(name, &unit_files), "{name}");
        }
    }

    #[test]
    fn test_count_failures_detects_early_exit() {
        let checked = ["a.service".to_string()];
        const CYCLE: &str = "\
sysinit.target: Found ordering cycle: a.service/stop after sysinit.target/stop - after a.service
sysinit.target: Job a.service/stop deleted to break ordering cycle starting with sysinit.target/stop
";
        const DEPENDENCY: &str =
            "/etc/systemd/system/dep.service:6: Special user nobody configured, this is not safe!\n";
        const NO_TEMP_DIR: &str = "Failed to setup working directory: Read-only file system\n";
        // Neither of these is about a checked unit
        for stderr in ["", CYCLE, DEPENDENCY] {
            let stats =
                count_failures(true, stderr, &checked, |_| true).expect("units were checked");
            assert_eq!(stats, VerifyStats::default(), "{stderr}");
        }
        // ...so they don't explain a non-zero exit either
        for stderr in [
            "Couldn't process aliases: Permission denied\n",
            "systemd-analyze: error while loading shared libraries: libsystemd-shared-261.so: cannot open\n",
            NO_TEMP_DIR,
            &format!("{CYCLE}{NO_TEMP_DIR}"),
            &format!("{DEPENDENCY}{NO_TEMP_DIR}"),
            "",
        ] {
            assert!(count_failures(false, stderr, &checked, |_| true).is_err(), "{stderr}");
        }
        for stderr in [
            "a.service: Command /nope is not executable: No such file or directory\n",
            // A cycle systemd can't break does fail the unit
            "a.service: Unable to break cycle starting with a.service/start\n\
             a.service: Failed to create a.service/start: Transaction order is cyclic.\n",
        ] {
            let stats =
                count_failures(false, stderr, &checked, |_| true).expect("not an early exit");
            assert_eq!(stats.total, 1, "{stderr}");
        }
    }

    #[test]
    fn test_count_failures_skips_hidden_binaries() {
        let checked = ["a.service", "b.service"].map(String::from);
        let hidden = |path: &Path| !path.starts_with("/root");
        const HIDDEN: &str =
            "a.service: Command /root/bin/a is not executable: Permission denied\n";

        // The only problem: neither a failure nor an early exit
        let stats = count_failures(false, HIDDEN, &checked, hidden).expect("units were checked");
        assert_eq!(stats, VerifyStats::default());
        // As root, or if the binary itself has no execute bit
        let stats = count_failures(false, HIDDEN, &checked, |_| true).expect("a failing unit");
        assert_eq!(stats.total, 1);
        // verify doesn't check a dependency's binary, so this explains no exit
        let dependency = HIDDEN.replace("a.service", "dep.service");
        assert!(count_failures(false, &dependency, &checked, hidden).is_err());
        // Other problems still count, for the same unit and for others
        for other in [
            "/etc/systemd/system/a.service:2: Unknown key 'Bogus' in section [Service], ignoring.\n",
            "b.service: Command /usr/bin/b is not executable: Permission denied\n",
            "b.service: Command /root/bin/b is not executable: No such file or directory\n",
        ] {
            let stats = count_failures(false, &format!("{HIDDEN}{other}"), &checked, hidden)
                .expect("a failing unit");
            assert_eq!(stats.total, 1, "{other}");
        }
    }

    #[test]
    fn test_can_look_up() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let binary = dir.path().join("binary");
        std::fs::write(&binary, "").expect("write binary");
        let set_mode = |path: &Path, mode| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod")
        };
        set_mode(&binary, 0o644);
        assert!(can_look_up(&binary), "not executable, but visible");
        assert!(can_look_up(&dir.path().join("missing")));

        set_mode(dir.path(), 0o000);
        let visible = can_look_up(&binary);
        set_mode(dir.path(), 0o700);
        // Root can look anywhere
        assert_eq!(visible, current_uid() == Some(0));
    }

    #[test]
    fn test_count_failures_only_for_checked_units() {
        let stderr = "\
/etc/systemd/system/a.service.d/override.conf:2: Unknown key 'Bogus' in section [Service], ignoring.
/usr/lib/systemd/system/getty@.service:3: Unknown key 'Bogus' in section [Service], ignoring.
/etc/systemd/system/blocked.service:6: Special user nobody configured, this is not safe!
Unit masked.service is masked.
";
        let checked = [
            "a.service",
            "getty@tty1.service",
            "getty@tty2.service",
            "ok.timer",
        ]
        .map(String::from);
        let stats = count_failures(false, stderr, &checked, |_| true).expect("units were checked");
        assert_eq!(stats.total, 2);
        assert_eq!(stats.by_type, HashMap::from([("service".to_string(), 2)]));
        assert_eq!(
            stats.failing_units,
            HashMap::from([
                ("a.service".to_string(), 1),
                ("getty@.service".to_string(), 1),
            ])
        );
    }

    #[test]
    fn test_count_failures_counts_problems_per_unit() {
        let stderr = "\
/etc/systemd/system/a.service:5: Unknown key 'Bogus' in section [Service], ignoring.
/etc/systemd/system/a.service.d/override.conf:2: Unknown key 'AlsoBogus' in section [Service], ignoring.
a.service: Command /usr/bin/a is not executable: No such file or directory
/usr/lib/systemd/system/getty@.service:3: Unknown key 'Bogus' in section [Service], ignoring.
/usr/lib/systemd/system/getty@.service:3: Unknown key 'Bogus' in section [Service], ignoring.
/usr/lib/systemd/system/getty@.service:4: Unknown key 'AlsoBogus' in section [Service], ignoring.
/usr/lib/systemd/system/getty@.service:4: Unknown key 'AlsoBogus' in section [Service], ignoring.
b.slice: Invalid setting
/etc/systemd/system/c.socket:1: Unknown key 'Bogus'
blocked.service: Unknown key 'Bogus'
";
        let checked = [
            "a.service",
            "getty@tty1.service",
            "getty@tty2.service",
            "b.slice",
            "c.socket",
        ]
        .map(String::from);
        let stats = count_failures(false, stderr, &checked, |_| true).expect("units were checked");
        // A unit with several problems is still one failing unit.
        assert_eq!(stats.total, 4);
        assert_eq!(
            stats.by_type,
            HashMap::from([
                ("service".to_string(), 2),
                ("slice".to_string(), 1),
                ("socket".to_string(), 1),
            ])
        );
        assert_eq!(
            stats.failing_units,
            HashMap::from([
                ("a.service".to_string(), 3),
                ("getty@.service".to_string(), 2),
                ("b.slice".to_string(), 1),
                ("c.socket".to_string(), 1),
            ])
        );
    }

    #[test]
    fn test_count_failures_without_failures() {
        let checked = ["a.service".to_string()];
        let stats = count_failures(true, "", &checked, |_| true).expect("units were checked");
        assert_eq!(stats, VerifyStats::default());
        assert!(stats.failing_units.is_empty());
    }

    #[test]
    fn test_verify_stats_default() {
        let stats = VerifyStats::default();
        assert_eq!(stats.total, 0);
        assert_eq!(stats.failing_units.len(), 0);
        assert_eq!(stats.by_type.len(), 0);
    }

    #[test]
    fn test_verify_stats_json_and_old_cache() {
        let stats = VerifyStats {
            total: 2,
            failing_units: HashMap::from([
                ("foo.service".to_string(), 2),
                ("bar.slice".to_string(), 1),
            ]),
            by_type: HashMap::from([("service".to_string(), 1), ("slice".to_string(), 1)]),
        };
        let json = serde_json::to_value(&stats).expect("serialize verify stats");
        assert_eq!(json["total"], serde_json::Value::from(2u64));
        assert_eq!(
            json["failing_units"]["foo.service"],
            serde_json::Value::from(2u64)
        );
        assert_eq!(
            json["failing_units"]["bar.slice"],
            serde_json::Value::from(1u64)
        );
        assert_eq!(json["service"], serde_json::Value::from(1u64));
        assert_eq!(json["slice"], serde_json::Value::from(1u64));
        assert_eq!(
            serde_json::from_value::<VerifyStats>(json).expect("deserialize verify stats"),
            stats
        );

        // A cache file written before failing_units existed must fail to
        // deserialize, so the cache ignores it and collects again, rather than
        // reading it as a host with no failing units.
        let old = r#"{"total":2,"service":1,"slice":1}"#;
        assert!(serde_json::from_str::<VerifyStats>(old).is_err());

        // A current result with no failures still records an empty map.
        let empty = serde_json::to_value(VerifyStats::default()).expect("serialize empty");
        assert_eq!(empty["failing_units"], serde_json::json!({}));
        assert_eq!(empty["total"], serde_json::Value::from(0u64));
    }

    #[test]
    fn test_parse_verify_output() {
        let stderr = r#"
/usr/lib/systemd/system/foo.service:4: Unknown section 'Service'. Ignoring.
bar.slice: Command /bin/foo is not executable: No such file or directory
Unit baz.timer not found.
test-with-error.target: Some error message here
"#;
        let failing = parse_verify_output(stderr);
        assert_eq!(failing.get("foo.service"), Some(&1));
        assert_eq!(failing.get("bar.slice"), Some(&1));
        assert_eq!(failing.get("baz.timer"), Some(&1));
        assert_eq!(failing.get("test-with-error.target"), Some(&1));
        assert_eq!(failing.len(), 4);
    }
}
