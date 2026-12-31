//! # self_stats module
//!
//! What monitord itself costs to run, from `/proc/self` and its own cgroup.
//! As a library this describes the process monitord is embedded in, e.g.
//! monitord-exporter.
//!
//! Needs no privileges: a process can always read its own `/proc` entries.
//! Time spent per collector is in `collector_timings`, not here.

use std::sync::Arc;

#[cfg(target_os = "linux")]
use procfs::process::{LimitValue, Process};
use thiserror::Error;
use tokio::sync::RwLock;

use crate::MonitordStats;

#[derive(Error, Debug)]
pub enum MonitordSelfStatsError {
    #[cfg(target_os = "linux")]
    #[error("Procfs error: {0}")]
    ProcfsError(#[from] procfs::ProcError),
    #[error("self stats are only supported on Linux")]
    Unsupported,
}

/// Resource usage of the monitord process.
///
/// `None` means the kernel had no data for that field. Every `*_usec`,
/// `*_faults` and `io_*` field only grows while the process runs.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, Eq, PartialEq)]
pub struct SelfStats {
    /// CPU time in user mode in microseconds, all threads (10ms resolution)
    pub cpu_user_usec: u64,
    /// CPU time in kernel mode in microseconds, all threads (10ms resolution)
    pub cpu_system_usec: u64,
    /// CPU time of finished child processes in microseconds, which is mostly
    /// `systemd-analyze` run by the verify and security collectors
    pub cpu_children_usec: u64,
    /// Resident memory in bytes (VmRSS)
    pub memory_rss_bytes: Option<u64>,
    /// Highest resident memory since the process started, in bytes (VmHWM)
    pub memory_peak_bytes: Option<u64>,
    /// Resident memory not backed by files, in bytes (RssAnon). A leak shows here
    pub memory_anon_bytes: Option<u64>,
    /// Open file descriptors
    pub fd_count: u64,
    /// Soft limit on open file descriptors. `None` when unlimited
    pub fd_limit: Option<u64>,
    /// Threads in the process
    pub threads: u64,
    /// Page faults that had to wait for a disk read
    pub major_faults: u64,
    /// Bytes read from storage, finished child processes included
    pub io_read_bytes: Option<u64>,
    /// Bytes written to storage, finished child processes included
    pub io_write_bytes: Option<u64>,
    /// Time the cgroup was held back by its CPU quota, in microseconds
    pub cpu_throttled_usec: Option<u64>,
    /// Time some task in the cgroup waited for CPU, in microseconds (PSI)
    pub cpu_pressure_usec: Option<u64>,
    /// Time some task in the cgroup waited for memory, in microseconds (PSI)
    pub memory_pressure_usec: Option<u64>,
    /// Time some task in the cgroup waited for IO, in microseconds (PSI)
    pub io_pressure_usec: Option<u64>,
}

/// The cgroup v2 path in `/proc/<pid>/cgroup`, from its `0::` line.
fn parse_cgroup_path(contents: &str) -> Option<&str> {
    contents.lines().find_map(|line| line.strip_prefix("0::"))
}

/// The `some` total from a PSI file, in microseconds.
///
/// Lines look like `some avg10=0.00 avg60=0.00 avg300=0.00 total=1194`.
fn parse_pressure_total(contents: &str) -> Option<u64> {
    contents
        .lines()
        .find_map(|line| line.strip_prefix("some "))?
        .split_whitespace()
        .find_map(|word| word.strip_prefix("total="))?
        .parse()
        .ok()
}

/// Fill in the fields that come from the cgroup directory `dir`. A file that
/// is missing (controller or PSI off) leaves its field `None`.
fn read_cgroup_fields(dir: &str, stats: &mut SelfStats) {
    let read = |file: &str| std::fs::read_to_string(format!("{dir}/{file}")).ok();
    let pressure = |file: &str| read(file).as_deref().and_then(parse_pressure_total);
    stats.cpu_throttled_usec = read("cpu.stat")
        .as_deref()
        .and_then(|contents| crate::cgroup::keyed_u64(contents, "throttled_usec"));
    stats.cpu_pressure_usec = pressure("cpu.pressure");
    stats.memory_pressure_usec = pressure("memory.pressure");
    stats.io_pressure_usec = pressure("io.pressure");
}

/// Read the stats of the current process.
#[cfg(target_os = "linux")]
pub fn get_self_stats() -> Result<SelfStats, MonitordSelfStatsError> {
    let process = Process::myself()?;
    let stat = process.stat()?;
    let status = process.status()?;
    let io = process.io().ok();
    let ticks_per_second = procfs::ticks_per_second().max(1);
    let usec = |ticks: u64| ticks.saturating_mul(1_000_000) / ticks_per_second;
    let bytes = |kib: Option<u64>| kib.map(|kib| kib.saturating_mul(1024));

    let mut stats = SelfStats {
        cpu_user_usec: usec(stat.utime),
        cpu_system_usec: usec(stat.stime),
        cpu_children_usec: usec(u64::try_from(stat.cutime + stat.cstime).unwrap_or(0)),
        memory_rss_bytes: bytes(status.vmrss),
        memory_peak_bytes: bytes(status.vmhwm),
        memory_anon_bytes: bytes(status.rssanon),
        fd_count: process.fd_count()? as u64,
        fd_limit: match process.limits()?.max_open_files.soft_limit {
            LimitValue::Value(limit) => Some(limit),
            LimitValue::Unlimited => None,
        },
        threads: status.threads,
        major_faults: stat.majflt,
        io_read_bytes: io.as_ref().map(|io| io.read_bytes),
        io_write_bytes: io.as_ref().map(|io| io.write_bytes),
        ..Default::default()
    };
    if let Some(path) = std::fs::read_to_string("/proc/self/cgroup")
        .ok()
        .as_deref()
        .and_then(parse_cgroup_path)
    {
        read_cgroup_fields(&format!("/sys/fs/cgroup{path}"), &mut stats);
    }
    Ok(stats)
}

#[cfg(not(target_os = "linux"))]
pub fn get_self_stats() -> Result<SelfStats, MonitordSelfStatsError> {
    Err(MonitordSelfStatsError::Unsupported)
}

/// Update the self stats, dropping the last run's if they can't be read.
///
/// Runs after the other collectors, so the totals include the current run.
/// `fd_count` is then what monitord keeps open between runs, not the most it
/// had open during one.
pub async fn update_self_stats(
    locked_monitord_stats: Arc<RwLock<MonitordStats>>,
) -> anyhow::Result<()> {
    let result = tokio::task::spawn_blocking(get_self_stats).await;
    let mut monitord_stats = locked_monitord_stats.write().await;
    monitord_stats.self_stats = None;
    monitord_stats.self_stats = Some(result??);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_cgroup_path() {
        assert_eq!(
            parse_cgroup_path("0::/system.slice/monitord.service\n"),
            Some("/system.slice/monitord.service")
        );
        // Hybrid hosts list the v1 controllers too
        assert_eq!(parse_cgroup_path("4:memory:/foo\n0::/bar\n"), Some("/bar"));
        assert_eq!(parse_cgroup_path("4:memory:/foo\n"), None);
    }

    #[test]
    fn test_parse_pressure_total() {
        let contents = "some avg10=0.00 avg60=1.50 avg300=0.00 total=8399\n\
                        full avg10=0.00 avg60=0.00 avg300=0.00 total=8205\n";
        assert_eq!(parse_pressure_total(contents), Some(8399));
        assert_eq!(parse_pressure_total(""), None);
        assert_eq!(parse_pressure_total("some avg10=0.00\n"), None);
    }

    #[test]
    fn test_read_cgroup_fields() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::write(
            dir.path().join("cpu.stat"),
            "usage_usec 9\nnr_throttled 2\nthrottled_usec 77\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("io.pressure"),
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n",
        )
        .unwrap();
        let mut stats = SelfStats::default();
        read_cgroup_fields(dir.path().to_str().unwrap(), &mut stats);
        assert_eq!(stats.cpu_throttled_usec, Some(77));
        assert_eq!(stats.io_pressure_usec, Some(5));
        // Missing files are no data, not zero
        assert_eq!(stats.cpu_pressure_usec, None);
        assert_eq!(stats.memory_pressure_usec, None);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn test_update_self_stats() {
        let locked_stats = Arc::new(RwLock::new(MonitordStats::default()));
        update_self_stats(locked_stats.clone())
            .await
            .expect("own procfs is readable");
        let before = locked_stats.read().await.self_stats.clone().unwrap();
        assert!(before.threads > 0);
        assert!(before.memory_rss_bytes > Some(0));
        assert!(before.memory_peak_bytes >= before.memory_anon_bytes);

        // Far more than the other tests in this process open or close
        let files: Vec<_> = (0..300)
            .map(|_| std::fs::File::open("/dev/null").unwrap())
            .collect();
        let after = get_self_stats().unwrap();
        assert!(after.fd_count >= files.len() as u64);
        assert!(after.fd_count > before.fd_count);
    }
}
