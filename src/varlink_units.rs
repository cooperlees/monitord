//! # units module
//!
//! All main systemd unit statistics. Counts of types of units, unit states and
//! queued jobs. We also house service specific statistics and system unit states.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use tokio::sync::RwLock;
use tracing::debug;
use tracing::error;

use tracing::warn;
use tracing::Instrument;

use crate::config::{name_is_listed, name_is_wanted};
use crate::timer::TimerStats;
use crate::unit_constants::{
    is_unit_unhealthy, is_unit_unhealthy_for_service, SystemdUnitActiveState, SystemdUnitLoadState,
    SYSTEMD_SERVICE_SUFFIX, SYSTEMD_TIMER_SUFFIX,
};
use crate::units::SystemdUnitStats;
use crate::varlink::metrics::{ListOutput, Metrics};
use crate::MachineStats;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use futures_util::stream::TryStreamExt;

pub const METRICS_SOCKET_PATH: &str = "/run/systemd/report/io.systemd.Manager";

/// One `io.systemd.Metrics.List` stream, awaited by every collector that reads
/// it in a cycle.
///
/// PID 1 serves varlink requests one at a time and the stream is its most
/// expensive call after a full `Unit.List`, so a second stream per cycle would
/// cost PID 1 the whole walk again and make both collectors wait on each other.
/// `Shared` needs a cloneable output, hence the `Arc`s.
pub type SharedMetrics =
    Shared<BoxFuture<'static, Result<Arc<Vec<ListOutput>>, Arc<anyhow::Error>>>>;

/// Parse a string value from a metric into an enum type, warning on failure
fn parse_metric_enum<T: FromStr>(metric: &ListOutput) -> Option<T> {
    if !metric.value().is_string() {
        warn!(
            "Metric {} has non-string value: {:?}",
            metric.name(),
            metric.value()
        );
        return None;
    }
    let value_str = metric.value_as_string();
    // Normalize hyphens to underscores to match enum variant names (e.g. "not-found" -> "not_found"),
    // mirroring the same replacement done in the D-Bus path (units.rs::parse_state).
    let normalized = value_str.replace('-', "_");
    match T::from_str(&normalized) {
        Ok(v) => Some(v),
        Err(_) => {
            warn!(
                "Metric {} has unrecognized value: {:?}",
                metric.name(),
                value_str
            );
            None
        }
    }
}

/// Check if a unit name should be skipped based on allowlist/blocklist
fn should_skip_unit(object_name: &str, config: &crate::config::UnitsConfig) -> bool {
    !name_is_wanted(
        object_name,
        &config.state_stats_allowlist,
        &config.state_stats_blocklist,
    )
}

/// The `[services]` units to ask PID 1 about, sorted.
///
/// `Unit.List` needs a unit's exact name, which the config may have lowercased,
/// so take it from the metrics stream. An entry the stream doesn't have, such as
/// an alias, is asked about as configured. The INI parser lowercased it, so an
/// alias with uppercase letters is still not found.
fn select_services(metrics: &[ListOutput], services: &HashSet<String>) -> Vec<String> {
    if services.is_empty() {
        return Vec::new();
    }
    let mut names: BTreeSet<String> = metrics
        .iter()
        .filter(|metric| metric.name_suffix() == "UnitLoadState")
        .filter_map(|metric| metric.object())
        .filter(|name| name_is_listed(name, services))
        .map(str::to_string)
        .collect();
    let unmatched: Vec<String> = services
        .iter()
        .filter(|entry| !names.iter().any(|name| name.eq_ignore_ascii_case(entry)))
        .cloned()
        .collect();
    names.extend(unmatched);
    names.into_iter().collect()
}

/// Parse state of a unit into our unit_states hash
///
/// `services` is the `[services]` config list: per-service stats are tracked
/// only for those units, mirroring the D-Bus path.
///
/// `has_load_state_totals` says whether this run's metrics include the exact
/// `UnitsByLoadStateTotal` family. When they do, the per-unit `UnitLoadState`
/// metrics must not also be counted into the load-state totals, or every unit
/// would be counted twice; the metric stream has no guaranteed ordering, so
/// the caller determines this up front rather than relying on which arrives
/// first.
pub fn parse_one_metric(
    stats: &mut SystemdUnitStats,
    metric: &ListOutput,
    config: &crate::config::UnitsConfig,
    services: &HashSet<String>,
    has_load_state_totals: bool,
) -> anyhow::Result<()> {
    let metric_name_suffix = metric.name_suffix();
    let object_name = metric.object_name();

    match metric_name_suffix {
        "UnitActiveState" => {
            if !config.state_stats || should_skip_unit(&object_name, config) {
                return Ok(());
            }
            let active_state: SystemdUnitActiveState = match parse_metric_enum(metric) {
                Some(v) => v,
                None => return Ok(()),
            };
            let unit_state = stats
                .unit_states
                .entry(object_name.to_string())
                .or_default();
            unit_state.active_state = active_state;
            unit_state.unhealthy =
                is_unit_unhealthy(unit_state.active_state, unit_state.load_state);
        }
        "UnitLoadState" => {
            let load_state: SystemdUnitLoadState = match parse_metric_enum(metric) {
                Some(v) => v,
                None => return Ok(()),
            };
            // Count aggregate load state totals, matching D-Bus parse_unit() behaviour
            // which counts every unit regardless of the state_stats allowlist. Skipped
            // when the exact UnitsByLoadStateTotal metric is available instead.
            if !has_load_state_totals {
                match load_state {
                    SystemdUnitLoadState::loaded => stats.loaded_units += 1,
                    SystemdUnitLoadState::masked => stats.masked_units += 1,
                    SystemdUnitLoadState::not_found => stats.not_found_units += 1,
                    _ => {}
                }
            }
            // Per-unit state tracking is gated by config.
            if !config.state_stats || should_skip_unit(&object_name, config) {
                return Ok(());
            }
            let unit_state = stats
                .unit_states
                .entry(object_name.to_string())
                .or_default();
            unit_state.load_state = load_state;
            unit_state.unhealthy =
                is_unit_unhealthy(unit_state.active_state, unit_state.load_state);
        }
        "NRestarts" => {
            // Service stats follow the [services] list (like the D-Bus path),
            // independent of the state_stats gating used for unit_states.
            if !name_is_listed(&object_name, services) {
                return Ok(());
            }
            if !metric.value().is_i64() {
                warn!(
                    "Metric {} has non-integer value: {:?}",
                    metric.name(),
                    metric.value()
                );
                return Ok(());
            }
            let value = metric.value_as_int();
            let nrestarts: u32 = match value.try_into() {
                Ok(v) => v,
                Err(_) => {
                    warn!(
                        "Metric {} has out-of-range value for u32: {}",
                        metric.name(),
                        value
                    );
                    return Ok(());
                }
            };
            stats
                .service_stats
                .entry(object_name.to_string())
                .or_default()
                .nrestarts = nrestarts;
        }
        "StatusErrno" => {
            // Per-service like NRestarts above: tracked for the [services] list only.
            if !name_is_listed(&object_name, services) {
                return Ok(());
            }
            if !metric.value().is_i64() {
                warn!(
                    "Metric {} has non-integer value: {:?}",
                    metric.name(),
                    metric.value()
                );
                return Ok(());
            }
            let value = metric.value_as_int();
            // systemd rejects a negative ERRNO= in sd_notify ("Numerical result
            // out of range") and emits this metric unsigned, so the value is
            // non-negative. It is still stored as i32 to match the D-Bus
            // StatusErrno property that ServiceStats is typed from, which is
            // what makes the conversion below worth checking.
            let status_errno: i32 = match value.try_into() {
                Ok(v) => v,
                Err(_) => {
                    warn!(
                        "Metric {} has out-of-range value for i32: {}",
                        metric.name(),
                        value
                    );
                    return Ok(());
                }
            };
            stats
                .service_stats
                .entry(object_name.to_string())
                .or_default()
                .status_errno = status_errno;
        }
        "UnitsByTypeTotal" => {
            if let Some(type_str) = metric.get_field_as_str("type") {
                if !metric.value().is_i64() {
                    warn!(
                        "Metric {} has non-integer value: {:?}",
                        metric.name(),
                        metric.value()
                    );
                    return Ok(());
                }
                let value = metric.value_as_int();
                let value: u64 = match value.try_into() {
                    Ok(v) => v,
                    Err(_) => {
                        warn!("Metric {} has negative value: {}", metric.name(), value);
                        return Ok(());
                    }
                };
                match type_str {
                    "automount" => stats.automount_units = value,
                    "device" => stats.device_units = value,
                    "mount" => stats.mount_units = value,
                    "path" => stats.path_units = value,
                    "scope" => stats.scope_units = value,
                    "service" => stats.service_units = value,
                    "slice" => stats.slice_units = value,
                    "socket" => stats.socket_units = value,
                    "target" => stats.target_units = value,
                    "timer" => stats.timer_units = value,
                    _ => debug!("Found unhandled unit type: {:?}", type_str),
                }
            }
        }
        "UnitsByLoadStateTotal" => {
            if let Some(load_state_str) = metric.get_field_as_str("load_state") {
                if !metric.value().is_i64() {
                    warn!(
                        "Metric {} has non-integer value: {:?}",
                        metric.name(),
                        metric.value()
                    );
                    return Ok(());
                }
                let value = metric.value_as_int();
                let value: u64 = match value.try_into() {
                    Ok(v) => v,
                    Err(_) => {
                        warn!("Metric {} has negative value: {}", metric.name(), value);
                        return Ok(());
                    }
                };
                match load_state_str {
                    "loaded" => stats.loaded_units = value,
                    "masked" => stats.masked_units = value,
                    "not-found" => stats.not_found_units = value,
                    // The remaining load states (stub, merged, error, bad-setting)
                    // have no counter, matching the D-Bus path.
                    _ => debug!("Found unhandled unit load state: {:?}", load_state_str),
                }
            }
        }
        "UnitsByStateTotal" => {
            if let Some(state_str) = metric.get_field_as_str("state") {
                if !metric.value().is_i64() {
                    warn!(
                        "Metric {} has non-integer value: {:?}",
                        metric.name(),
                        metric.value()
                    );
                    return Ok(());
                }
                let value = metric.value_as_int();
                let value: u64 = match value.try_into() {
                    Ok(v) => v,
                    Err(_) => {
                        warn!("Metric {} has negative value: {}", metric.name(), value);
                        return Ok(());
                    }
                };
                match state_str {
                    "activating" => stats.activating_units = value,
                    "active" => stats.active_units = value,
                    "failed" => stats.failed_units = value,
                    "inactive" => stats.inactive_units = value,
                    // Other states (reloading, deactivating, maintenance,
                    // refreshing) have no counter, matching the D-Bus path
                    // which also only counts the four states above.
                    _ => debug!("Found unhandled unit state: {:?}", state_str),
                }
            }
        }
        "JobsQueued" => {
            if !metric.value().is_i64() {
                warn!(
                    "Metric {} has non-integer value: {:?}",
                    metric.name(),
                    metric.value()
                );
                return Ok(());
            }
            let value = metric.value_as_int();
            match value.try_into() {
                Ok(value) => stats.jobs_queued = value,
                Err(_) => {
                    warn!("Metric {} has negative value: {}", metric.name(), value);
                }
            }
        }
        "UnitsTotal" => {
            if !metric.value().is_i64() {
                warn!(
                    "Metric {} has non-integer value: {:?}",
                    metric.name(),
                    metric.value()
                );
                return Ok(());
            }
            let value = metric.value_as_int();
            match value.try_into() {
                Ok(value) => stats.total_units = value,
                Err(_) => {
                    warn!("Metric {} has negative value: {}", metric.name(), value);
                }
            }
        }
        "StateChangeTimestamp" => {
            if !config.state_stats
                || !config.state_stats_time_in_state
                || should_skip_unit(&object_name, config)
            {
                return Ok(());
            }
            if !metric.value().is_i64() {
                warn!(
                    "Metric {} has non-integer value: {:?}",
                    metric.name(),
                    metric.value()
                );
                return Ok(());
            }
            let state_change_usec: u64 = match metric.value_as_int().try_into() {
                Ok(value) => value,
                Err(_) => {
                    warn!(
                        "Metric {} has out-of-range value: {}",
                        metric.name(),
                        metric.value_as_int()
                    );
                    return Ok(());
                }
            };
            let now_usec = match SystemTime::now().duration_since(UNIX_EPOCH) {
                Ok(elapsed) => elapsed.as_secs() * 1_000_000 + u64::from(elapsed.subsec_micros()),
                Err(err) => {
                    warn!("System clock error computing time in state: {:?}", err);
                    return Ok(());
                }
            };
            // A zero/unknown timestamp leaves the entry untouched: the shared
            // helper returns None instead of a bogus huge elapsed time.
            let Some(elapsed) = crate::units::compute_time_in_state(now_usec, state_change_usec)
            else {
                return Ok(());
            };
            stats
                .unit_states
                .entry(object_name.to_string())
                .or_default()
                .time_in_state_usecs = Some(elapsed);
        }
        _ => debug!("Found unhandled metric: {:?}", metric.name()),
    }

    Ok(())
}

/// Collect all metrics from the varlink socket.
/// Runs on a blocking thread with a dedicated runtime because the zlink
/// stream is !Send and cannot be held across await points in a Send future.
pub(crate) async fn collect_metrics(
    endpoint: crate::varlink::endpoint::VarlinkEndpoint,
) -> anyhow::Result<Vec<ListOutput>> {
    tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async move {
            let mut conn = endpoint.connect().await?;
            let stream = conn.list().await?;
            futures_util::pin_mut!(stream);

            let mut metrics = Vec::new();
            let mut count = 0;
            while let Some(result) = stream.try_next().await? {
                let result: std::result::Result<ListOutput, _> = result;
                match result {
                    Ok(metric) => {
                        debug!("Metrics {}: {:?}", count, metric);
                        count += 1;
                        metrics.push(metric);
                    }
                    Err(e) => {
                        debug!("Error deserializing metric {}: {:?}", count, e);
                        return Err(anyhow::anyhow!(e));
                    }
                }
            }
            Ok(metrics)
        })
    })
    .await?
}

/// What the units pass learned from the metrics stream that the detail pass
/// needs next.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UnitDiscovery {
    /// Every timer unit, sorted.
    pub timer_names: Vec<String>,
    /// The `[services]` units under their real names (see `select_services`).
    pub service_names: Vec<String>,
    /// `io.systemd.Manager.ReloadCount`, which invalidates every reload cache.
    pub reload_count: Option<u64>,
    /// `UnitsLoadTimestamp` from `Manager.Describe`, the other half of the
    /// reload cache key (see `ReloadEpoch`). Filled in by `update_unit_stats`.
    pub units_load: UnitsLoad,
    /// Realtime `StateChangeTimestamp` of every unit in the stream, which says
    /// whether a cached timer is still current.
    pub state_changes: HashMap<String, u64>,
    /// `NRestarts` per `[services]` unit, for units the stream carried a
    /// usable value for. Fresh every cycle, so it wins over a cached reply.
    pub nrestarts: HashMap<String, u32>,
    /// `StatusErrno` per `[services]` unit, same rules as `nrestarts`. It can
    /// move with an sd_notify `ERRNO=` while the unit holds its state.
    pub status_errno: HashMap<String, i32>,
}

/// More endpoints than this and a [`ReloadCache`] starts over, so machines
/// coming and going cannot grow it forever.
const MAX_CACHED_ENDPOINTS: usize = 64;

/// Per-unit answers from the previous cycle, per varlink endpoint, that only
/// change when unit files are reloaded.
///
/// `Unit.List` has no way to ask for less than the whole ~7KB reply, and PID 1
/// serves those one at a time, so every lookup skipped here is PID 1 time saved
/// on each cycle.
///
/// Entries live as long as the [`ReloadEpoch`] holds still. Compared with `!=`
/// since a `daemon-reexec` resets `ReloadCount` to 0 rather than bumping it.
/// Only units used last cycle are kept, so one that ran or went away since is
/// asked about again.
///
/// A process static because the exporter calls `stat_collector` once per scrape,
/// so nothing owned by that call would outlive a cycle.
#[derive(Debug)]
struct ReloadCache<V> {
    endpoints: HashMap<String, (ReloadEpoch, HashMap<String, V>)>,
}

impl<V> Default for ReloadCache<V> {
    fn default() -> Self {
        Self {
            endpoints: HashMap::new(),
        }
    }
}

/// Oneshot verdicts. The oneshot override wants `Service.Type` for every
/// inactive service: on a host with 103 of them that is ~140ms of PID 1 a cycle.
static ONESHOT_TYPE_CACHE: LazyLock<Mutex<ReloadCache<bool>>> = LazyLock::new(Mutex::default);

/// Timer stats. Each timer costs two lookups, itself and the unit it triggers:
/// on a host with 26 timers that is ~80ms of PID 1 a cycle.
static TIMER_STATS_CACHE: LazyLock<Mutex<ReloadCache<CachedTimer>>> = LazyLock::new(Mutex::default);

/// `[services]` replies. Each is a full `Unit.List` (~12-17KB of serialized
/// context and runtime) that PID 1 builds one at a time: on a slow PID 1 that
/// is 45-70ms per service per cycle, for fields that barely move (#244).
static SERVICE_DETAILS_CACHE: LazyLock<Mutex<ReloadCache<CachedService>>> =
    LazyLock::new(Mutex::default);

/// A poisoned lock only means a panic elsewhere mid-update. The worst that
/// leaves behind is a missing entry, which costs a lookup, so it must not take
/// the units collector down with it.
fn lock_cache<V>(
    cache: &'static Mutex<ReloadCache<V>>,
) -> std::sync::MutexGuard<'static, ReloadCache<V>> {
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What PID 1's `Manager.Describe` said about `UnitsLoadTimestamp`.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UnitsLoad {
    /// Describe was not available this cycle (no varlink, or it failed).
    #[default]
    Unknown,
    /// Describe answered without one: PID 1 has neither reloaded nor
    /// reexecuted since boot.
    NeverReloaded,
    /// Realtime usec of PID 1's last daemon-reload or daemon-reexec.
    At(u64),
}

impl UnitsLoad {
    pub fn from_runtime(runtime: &crate::varlink::manager::ManagerRuntime) -> Self {
        match runtime.units_load_timestamp.and_then(|ts| ts.realtime) {
            Some(usec) => Self::At(usec),
            None => Self::NeverReloaded,
        }
    }
}

/// What every reload cache is keyed on: anything that re-reads unit files
/// must change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReloadEpoch {
    reload_count: u64,
    units_load: UnitsLoad,
}

/// The [`ReloadEpoch`] to key every reload cache on, or None to skip them.
///
/// PID 1 does not serialize `ReloadCount`, so a `daemon-reexec` resets it to 0.
/// From a nonzero count that is a change like any reload, but from 0 it is not,
/// and a reexec keeps every unit's StateChangeTimestamp while timers re-enter
/// waiting with a freshly drawn `RandomizedDelaySec`, and a service's config
/// fields (`RestartUSec`, `WatchdogUSec`, `Type`, ...) are re-read from disk.
///
/// `UnitsLoadTimestamp` closes that gap: every reload and every reexec sets it,
/// and it is absent only until the first of either since boot. So with it a
/// count of 0 is as good a key as any other, which matters because a host that
/// never reloads after boot would otherwise run uncached until it does. Without
/// Describe (Unknown) the old rule stands: a count of 0 can't be trusted.
///
/// Version dependency: `NeverReloaded` trusts that an absent field means PID 1
/// really has not reloaded, which only holds where Describe can send it. It is
/// in the `io.systemd.Manager` IDL from v259 (checked against 259.9), and this
/// path needs v260+ for the metrics stream and v261+ for `Unit.List` contexts,
/// so every PID 1 that gets here has it. If this path is ever backported below
/// the field's introduction, gate `NeverReloaded` on the systemd version (treat
/// it as `Unknown`), or a reexec from 0 on a field-less PID 1 would go unseen.
fn reload_epoch(reload_count: Option<u64>, units_load: UnitsLoad) -> Option<ReloadEpoch> {
    let reload_count = reload_count?;
    if reload_count == 0 && units_load == UnitsLoad::Unknown {
        return None;
    }
    Some(ReloadEpoch {
        reload_count,
        units_load,
    })
}

impl<V> ReloadCache<V> {
    /// Hand over what is still valid for `endpoint`, leaving nothing behind:
    /// `store` puts back the set this cycle actually used.
    fn take(&mut self, endpoint: &str, epoch: Option<ReloadEpoch>) -> HashMap<String, V> {
        match (self.endpoints.remove(endpoint), epoch) {
            (Some((cached_epoch, entries)), Some(epoch)) if cached_epoch == epoch => entries,
            _ => HashMap::new(),
        }
    }

    /// Without a usable [`ReloadEpoch`] nothing could ever invalidate the
    /// entry, so it is not kept.
    fn store(&mut self, endpoint: String, epoch: Option<ReloadEpoch>, entries: HashMap<String, V>) {
        let Some(epoch) = epoch else {
            debug!("No usable reload epoch, not caching unit details for {endpoint}");
            return;
        };
        if self.endpoints.len() >= MAX_CACHED_ENDPOINTS {
            self.endpoints.clear();
        }
        self.endpoints.insert(endpoint, (epoch, entries));
    }
}

/// A timer's stats, and the state change timestamps they were read under.
///
/// Every field of [`TimerStats`] is either config, which only a reload changes,
/// or moves with a state change that bumps one of these two timestamps. PID 1's
/// `timer_set_state()` calls `unit_notify()`, which stamps the unit on every
/// low-level state change, even one that maps to the same active state: firing,
/// re-arming and the recalculation after a clock or timezone change all go
/// through it, so `LastTrigger` and the next elapse cannot move on their own.
/// The two service fields are the triggered unit's own `StateChangeTimestamp`.
///
/// The timestamps come from the metrics stream, which is read before the lookups.
/// A timer firing in between leaves a key older than its stats, which only
/// costs a refetch next cycle, never a stale answer.
#[derive(Clone, Debug, PartialEq)]
struct CachedTimer {
    timer_changed: u64,
    triggered: String,
    triggered_changed: u64,
    stats: TimerStats,
}

impl CachedTimer {
    /// `None` when the stream lacks either timestamp, so the timer is not cached.
    fn new(
        timer: &str,
        triggered: &str,
        state_changes: &HashMap<String, u64>,
        stats: TimerStats,
    ) -> Option<Self> {
        Some(Self {
            timer_changed: *state_changes.get(timer)?,
            triggered: triggered.to_string(),
            triggered_changed: *state_changes.get(triggered)?,
            stats,
        })
    }

    /// Neither the timer nor the unit it triggers has changed state since.
    fn is_current(&self, timer: &str, state_changes: &HashMap<String, u64>) -> bool {
        state_changes.get(timer) == Some(&self.timer_changed)
            && state_changes.get(&self.triggered) == Some(&self.triggered_changed)
    }
}

/// A `[services]` unit's `Unit.List` reply, and the state change timestamp it
/// was read under.
///
/// What `map_service_stats` takes from the reply is either a timestamp that
/// moves with `StateChangeTimestamp` (active enter/exit, inactive exit, the
/// state change itself), config that only a reload changes (`RestartUSec`,
/// `TimeoutCleanUSec`, `WatchdogUSec`), or the cgroup path and main/control
/// PIDs, which a unit only gets or loses by changing state. `NRestarts` and
/// `StatusErrno` come fresh from the metrics stream every cycle, and cgroup
/// counters from cgroupfs, so neither is served from here.
///
/// A few can still move under a steady state: `WATCHDOG_USEC=` and `MAINPID=`
/// notifications, or `systemctl set-property`. `fetched_at` bounds how long
/// such a change can go unseen (`service_details_cache_max_age_secs`).
///
/// Like `CachedTimer`, the timestamp is read from the metrics stream before
/// the lookup, so a unit changing state in between only costs a refetch.
#[derive(Clone, Debug)]
struct CachedService {
    state_changed: u64,
    fetched_at: Instant,
    output: crate::varlink::unit::ListOutput,
}

impl CachedService {
    /// `None` when the stream lacks the unit's timestamp, so it is not cached.
    fn new(
        name: &str,
        state_changes: &HashMap<String, u64>,
        fetched_at: Instant,
        output: crate::varlink::unit::ListOutput,
    ) -> Option<Self> {
        Some(Self {
            state_changed: *state_changes.get(name)?,
            fetched_at,
            output,
        })
    }

    /// The unit has not changed state since, and the reply is not too old.
    fn is_current(
        &self,
        name: &str,
        state_changes: &HashMap<String, u64>,
        max_age: Duration,
    ) -> bool {
        state_changes.get(name) == Some(&self.state_changed) && self.fetched_at.elapsed() < max_age
    }
}

/// Last cycle's entry for `name`, if it is still current.
fn take_current_service(
    known: &mut HashMap<String, CachedService>,
    name: &str,
    state_changes: &HashMap<String, u64>,
    max_age: Duration,
) -> Option<CachedService> {
    known
        .remove(name)
        .filter(|entry| entry.is_current(name, state_changes, max_age))
}

/// Put the per-cycle `NRestarts` / `StatusErrno` from the metrics stream back
/// over what a (possibly cached) `Unit.List` reply said.
///
/// Each field is overridden only when the stream carried a usable value for
/// that unit, so a missing metric falls back to the reply rather than to 0.
fn merge_service_stats(
    existing: &mut HashMap<String, crate::units::ServiceStats>,
    detailed: HashMap<String, crate::units::ServiceStats>,
    discovery: &UnitDiscovery,
) {
    for (name, mut stats) in detailed {
        if let Some(nrestarts) = discovery.nrestarts.get(&name) {
            stats.nrestarts = *nrestarts;
        }
        if let Some(status_errno) = discovery.status_errno.get(&name) {
            stats.status_errno = *status_errno;
        }
        existing.insert(name, stats);
    }
}

/// Prepare the shared metrics stream for one collection cycle.
///
/// Nothing is sent until a collector awaits it, so building this for a cycle
/// where every reader uses D-Bus costs nothing.
pub fn shared_metrics(endpoint: crate::varlink::endpoint::VarlinkEndpoint) -> SharedMetrics {
    async move {
        collect_metrics(endpoint)
            .await
            .map(Arc::new)
            .map_err(Arc::new)
    }
    .boxed()
    .shared()
}

/// Await the shared stream, turning its shared error back into an owned one.
///
/// Each awaiter gets its own span, covering how long it waited: the one stream
/// can't be a child of all of them.
#[tracing::instrument(level = "debug", name = "varlink_metrics_wait", skip_all)]
pub(crate) async fn await_metrics(shared: SharedMetrics) -> anyhow::Result<Arc<Vec<ListOutput>>> {
    shared
        .await
        .map_err(|err| anyhow::anyhow!("{:#}", err))
        .map_err(|err| err.context("io.systemd.Metrics.List failed"))
}

pub async fn parse_metrics(
    stats: &mut SystemdUnitStats,
    metrics: SharedMetrics,
    config: &crate::config::UnitsConfig,
    services: &HashSet<String>,
) -> anyhow::Result<UnitDiscovery> {
    // Parity with the D-Bus path's UnitsCollectionTimings: list_units_ms is the
    // bulk fetch (varlink List on io.systemd.Manager), per_unit_loop_ms is the
    // local parse loop plus the io.systemd.Unit.List detail pass that follows
    // it. All three *_dbus_fetches counters stay 0 on the host varlink path,
    // which no longer touches D-Bus at all; they only move for containers,
    // which cannot reach their own varlink sockets (#211), or when the unit
    // socket is unusable and the whole collection is redone over D-Bus.
    let bulk_fetch_start = Instant::now();
    let metrics = await_metrics(metrics).await?;
    let bulk_fetch_elapsed = bulk_fetch_start.elapsed();
    stats.collection_timings.list_units_ms = bulk_fetch_elapsed.as_secs_f64() * 1000.0;

    let parse_loop_start = Instant::now();
    let has_load_state_totals = metrics
        .iter()
        .any(|metric| metric.name_suffix() == "UnitsByLoadStateTotal");
    for metric in metrics.iter() {
        parse_one_metric(stats, metric, config, services, has_load_state_totals)?;
    }
    // Timer units are enumerated from the metrics we already have rather than
    // from a second bulk call: every unit appears here as a metric object, so
    // this costs a scan of a vector we fetched anyway. Mirrors how the D-Bus
    // path picks timers out of its ListUnits reply.
    let timer_names: BTreeSet<String> = metrics
        .iter()
        .filter_map(|metric| metric.object())
        .filter(|object| object.ends_with(SYSTEMD_TIMER_SUFFIX))
        .map(|object| object.to_string())
        .collect();

    let parse_loop_elapsed = parse_loop_start.elapsed();
    stats.collection_timings.per_unit_loop_ms = parse_loop_elapsed.as_secs_f64() * 1000.0;

    let reload_count = metrics
        .iter()
        .find(|metric| metric.name_suffix() == "ReloadCount")
        .and_then(|metric| metric.value().as_u64());

    // Read regardless of the state_stats gating in parse_one_metric: these are
    // cache keys, not output.
    let state_changes = metrics
        .iter()
        .filter(|metric| metric.name_suffix() == "StateChangeTimestamp")
        .filter_map(|metric| Some((metric.object()?.to_string(), metric.value().as_u64()?)))
        .collect();

    // Same conversions parse_one_metric applies, so an out-of-range value is
    // absent here rather than a 0 that would mask the reply's value.
    let service_metric = |suffix: &'static str| {
        metrics
            .iter()
            .filter(move |metric| metric.name_suffix() == suffix)
            .filter_map(|metric| {
                let object = metric.object()?;
                name_is_listed(object, services).then_some(())?;
                Some((object.to_string(), metric.value().as_i64()?))
            })
    };
    let nrestarts = service_metric("NRestarts")
        .filter_map(|(name, value)| Some((name, u32::try_from(value).ok()?)))
        .collect();
    let status_errno = service_metric("StatusErrno")
        .filter_map(|(name, value)| Some((name, i32::try_from(value).ok()?)))
        .collect();

    Ok(UnitDiscovery {
        timer_names: timer_names.into_iter().collect(),
        service_names: select_services(&metrics, services),
        reload_count,
        units_load: UnitsLoad::Unknown,
        state_changes,
        nrestarts,
        status_errno,
    })
}

/// Select unit names whose health needs a service-type check.
///
/// Mirrors the condition in `units::parse_state`: only inactive, loaded
/// `.service` units can be rescued by the oneshot override, so only those
/// need the `Service.Type` lookup. Pure function over already collected
/// stats, so it runs under a read lock without any I/O.
pub fn select_oneshot_candidates(
    stats: &SystemdUnitStats,
    config: &crate::config::UnitsConfig,
) -> Vec<String> {
    if !config.ignore_inactive_oneshot_services {
        return Vec::new();
    }
    stats
        .unit_states
        .iter()
        .filter(|(name, state)| {
            name.ends_with(SYSTEMD_SERVICE_SUFFIX)
                && matches!(state.active_state, SystemdUnitActiveState::inactive)
                && matches!(state.load_state, SystemdUnitLoadState::loaded)
        })
        .map(|(name, _)| name.clone())
        .collect()
}

/// Recompute `unhealthy` for tracked units given resolved service types.
///
/// Units missing from `oneshot_types` (lookup failed or never a candidate)
/// are treated as "not oneshot", matching the D-Bus path's assumption.
pub fn apply_oneshot_types(
    stats: &mut SystemdUnitStats,
    oneshot_types: &HashMap<String, bool>,
    config: &crate::config::UnitsConfig,
) {
    if !config.ignore_inactive_oneshot_services {
        return;
    }
    for (unit_name, unit_state) in stats.unit_states.iter_mut() {
        let is_oneshot = oneshot_types.get(unit_name).copied().unwrap_or(false);
        unit_state.unhealthy = is_unit_unhealthy_for_service(
            unit_state.active_state,
            unit_state.load_state,
            is_oneshot,
            config.ignore_inactive_oneshot_services,
        );
    }
}

/// Refuse a `Unit.List` reply that carries no per-type context section.
///
/// systemd v258 through v260 answer `Unit.List` successfully but without the
/// per-type context sections: `src/core/varlink-service.c` and
/// `src/core/varlink-timer.c` both land in v261. Without this check every field
/// would map to its default on those versions, the call would look like a
/// success, and the D-Bus fallback would never run — silently wrong numbers
/// rather than a visible failure.
///
/// Only the unit types monitord maps are checked, so an unexpected type listed
/// in `[services]` is treated as a config mistake rather than an old systemd.
fn require_unit_context(
    name: &str,
    output: &crate::varlink::unit::ListOutput,
) -> anyhow::Result<()> {
    let context = output.context.as_ref();
    let (section, present) = if name.ends_with(SYSTEMD_SERVICE_SUFFIX) {
        (
            "Service",
            context
                .and_then(|context| context.service.as_ref())
                .is_some(),
        )
    } else if name.ends_with(SYSTEMD_TIMER_SUFFIX) {
        (
            "Timer",
            context.and_then(|context| context.timer.as_ref()).is_some(),
        )
    } else {
        return Ok(());
    };
    if !present {
        anyhow::bail!(
            "{} came back with no context.{}: this systemd is older than v261, \
             where io.systemd.Unit gained the per-type context sections",
            name,
            section
        );
    }
    Ok(())
}

/// Pick the timers to collect, applying the same `[timers]` gating as the
/// D-Bus path in `units::parse_unit_state`.
fn select_timers(timer_names: &[String], config: &crate::config::TimersConfig) -> Vec<String> {
    if !config.enabled {
        return Vec::new();
    }
    timer_names
        .iter()
        .filter(|name| name_is_wanted(name, &config.allowlist, &config.blocklist))
        .cloned()
        .collect()
}

/// Collect per-unit detail over varlink: `ServiceStats` for the `[services]`
/// list, the tracked timers, and the service types the oneshot health override
/// needs.
///
/// Both come from `io.systemd.Unit.List`, through one connection and one cache,
/// so a unit wanted by both is fetched once. This replaces the per-service and
/// oneshot-type D-Bus fetches the varlink path used to fall back to.
///
/// Selection runs under a read lock and the varlink round trips hold no lock at
/// all, so they never block other collectors on the shared `MachineStats` lock.
#[tracing::instrument(
    level = "debug",
    name = "varlink_unit_details",
    skip_all,
    fields(
        services = discovery.service_names.len(),
        services_from_cache,
        oneshot_candidates,
        oneshots_from_cache,
        timers,
        timers_from_cache,
        fetches,
    )
)]
pub async fn apply_unit_details(
    endpoint: &crate::varlink::endpoint::VarlinkEndpoint,
    locked_machine_stats: &Arc<RwLock<MachineStats>>,
    config: &crate::config::Config,
    fs_root: &str,
    discovery: &UnitDiscovery,
) -> anyhow::Result<()> {
    let candidates = {
        let machine_stats = locked_machine_stats.read().await;
        select_oneshot_candidates(&machine_stats.units, &config.units)
    };
    let timers = select_timers(&discovery.timer_names, &config.timers);
    if candidates.is_empty() && discovery.service_names.is_empty() && timers.is_empty() {
        return Ok(());
    }

    let fetch_start = Instant::now();
    let mut lookup = crate::varlink_unit::UnitLookup::connect(endpoint).await?;
    let cache_key = endpoint.to_string();

    // Phase 1: resolve every wanted service, from last cycle's reply while the
    // unit holds its state (see `CachedService`), else over varlink
    // (sequential — PID 1 serves these one at a time).
    let service_max_age = Duration::from_secs(config.units.service_details_cache_max_age_secs);
    let epoch = reload_epoch(discovery.reload_count, discovery.units_load);
    let service_epoch = epoch.filter(|_| !service_max_age.is_zero());
    let mut known_services = lock_cache(&SERVICE_DETAILS_CACHE).take(&cache_key, service_epoch);
    let mut service_outputs: Vec<(String, crate::varlink::unit::ListOutput, Instant)> = Vec::new();
    let mut services_from_cache: u64 = 0;
    for name in &discovery.service_names {
        if let Some(entry) = take_current_service(
            &mut known_services,
            name,
            &discovery.state_changes,
            service_max_age,
        ) {
            lookup.seed(name, entry.output.clone());
            // The original fetch time rides along, so a hit never extends
            // the entry's max age.
            service_outputs.push((name.clone(), entry.output, entry.fetched_at));
            services_from_cache += 1;
            continue;
        }
        // Taken before the call, so the max age also covers the round trip:
        // an entry can only expire early, never late.
        let fetched_at = Instant::now();
        let Some(output) = lookup.get(name).await? else {
            continue;
        };
        // Cloned so the cache entry stays available to the oneshot pass below.
        let output = output.clone();
        require_unit_context(name, &output)?;
        service_outputs.push((name.clone(), output, fetched_at));
    }

    // Phase 2: read every service's cgroup files concurrently. No IPC here,
    // just local filesystem reads, so all units go out in one batch.
    // `host_memory` is read once here and shared by every service rather
    // than once per service inside the reader.
    let host_memory = crate::cgroup::read_host_memory().await;
    let cgroups_span = tracing::debug_span!("service_cgroups", services = service_outputs.len());
    let service_cgroups =
        futures_util::future::join_all(service_outputs.iter().map(|(_, output, _)| {
            let cgroup_path = output
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.cgroup.as_ref())
                .and_then(|cgroup| cgroup.path.as_deref())
                .unwrap_or("");
            // Main + control PIDs, folded into the process count the way
            // `GetProcesses` does (both can sit outside the cgroup).
            let service = output
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.service.as_ref());
            let pid = |pick: fn(
                &crate::varlink::unit::ServiceRuntime,
            ) -> Option<&crate::varlink::unit::ProcessId>| {
                service.and_then(pick).and_then(|process| process.pid)
            };
            // An empty cgroup path (inactive unit) short-circuits inside
            // `read_service_cgroup`, with every field falling back to the
            // reply values inside `map_service_stats`.
            let extra_pids: Vec<u32> = [
                pid(|service| service.main_pid.as_ref()),
                pid(|service| service.control_pid.as_ref()),
            ]
            .into_iter()
            .flatten()
            .collect();
            async move {
                crate::cgroup::read_service_cgroup(fs_root, cgroup_path, &extra_pids, host_memory)
                    .await
            }
        }))
        .instrument(cgroups_span)
        .await;

    let mut service_stats: HashMap<String, crate::units::ServiceStats> = HashMap::new();
    let mut cached_services: HashMap<String, CachedService> = HashMap::new();
    for ((name, output, fetched_at), cgroup) in service_outputs.into_iter().zip(service_cgroups) {
        service_stats.insert(
            name.clone(),
            crate::varlink_unit::map_service_stats(&output, &cgroup),
        );
        if crate::varlink_unit::uses_reply_cgroup_fallback(&output, &cgroup) {
            continue;
        }
        if let Some(entry) = CachedService::new(&name, &discovery.state_changes, fetched_at, output)
        {
            cached_services.insert(name, entry);
        }
    }
    lock_cache(&SERVICE_DETAILS_CACHE).store(cache_key.clone(), service_epoch, cached_services);

    // Type= is re-read from disk on a reexec too, hence the epoch, not the count.
    let known_types = lock_cache(&ONESHOT_TYPE_CACHE).take(&cache_key, epoch);
    let mut oneshot_types: HashMap<String, bool> = HashMap::new();
    let mut oneshots_from_cache: u64 = 0;
    for name in candidates {
        if let Some(is_oneshot) = known_types.get(&name) {
            oneshot_types.insert(name, *is_oneshot);
            oneshots_from_cache += 1;
        } else if let Some(output) = lookup.get(&name).await? {
            let output = output.clone();
            require_unit_context(&name, &output)?;
            oneshot_types.insert(name, crate::varlink_unit::is_oneshot(&output));
        }
    }
    lock_cache(&ONESHOT_TYPE_CACHE).store(cache_key.clone(), epoch, oneshot_types.clone());

    // Timers need a second unit each — the one they trigger — for its state
    // change timestamps. That unit is often already in [services], which is
    // where the lookup cache earns its place. A timer whose two units have not
    // changed state since last cycle skips both lookups (see `CachedTimer`).
    let known_timers = lock_cache(&TIMER_STATS_CACHE).take(&cache_key, epoch);
    let mut cached_timers: HashMap<String, CachedTimer> = HashMap::new();
    let mut timer_stats: HashMap<String, TimerStats> = HashMap::new();
    let mut timers_from_cache: u64 = 0;
    for name in timers {
        if let Some(entry) = known_timers
            .get(&name)
            .filter(|entry| entry.is_current(&name, &discovery.state_changes))
        {
            timer_stats.insert(name.clone(), entry.stats.clone());
            cached_timers.insert(name, entry.clone());
            timers_from_cache += 1;
            continue;
        }
        let Some(output) = lookup.get(&name).await? else {
            continue;
        };
        let output = output.clone();
        require_unit_context(&name, &output)?;
        // If the triggered unit cannot be resolved the timer is still reported,
        // with its own fields intact and the two trigger timestamps at 0. The
        // D-Bus path instead drops the timer entirely, because its GetUnit call
        // errors and the whole per-timer fetch is abandoned. Keeping it is the
        // more useful of the two: a timer whose target is unloaded still has a
        // real accuracy, next elapse and last trigger worth reporting.
        let triggered_name = crate::varlink_unit::timer_triggered_unit(&output);
        let triggered = match triggered_name {
            Some(triggered) => lookup.get(triggered).await?.cloned(),
            None => {
                error!("{}: No service unit name found for timer.", name);
                None
            }
        };
        let stats = crate::varlink_unit::map_timer_stats(&output, triggered.as_ref());
        // An unresolved trigger is asked about again rather than cached.
        if let Some(entry) = triggered_name
            .filter(|_| triggered.is_some())
            .and_then(|triggered| {
                CachedTimer::new(&name, triggered, &discovery.state_changes, stats.clone())
            })
        {
            cached_timers.insert(name.clone(), entry);
        }
        timer_stats.insert(name, stats);
    }
    lock_cache(&TIMER_STATS_CACHE).store(cache_key, epoch, cached_timers);

    let fetch_elapsed_ms = fetch_start.elapsed().as_secs_f64() * 1000.0;
    debug!(
        "Varlink unit details: {} unit(s) fetched ({:.2}ms, slowest {:.2}ms) for {} service(s) ({} cached) + {} oneshot candidate(s) ({} cached) + {} timer(s) ({} cached) in {:.2}ms",
        lookup.fetches(),
        lookup.fetch_total().as_secs_f64() * 1000.0,
        lookup.fetch_max().as_secs_f64() * 1000.0,
        discovery.service_names.len(),
        services_from_cache,
        oneshot_types.len(),
        known_types.len(),
        timer_stats.len(),
        timers_from_cache,
        fetch_elapsed_ms
    );
    let span = tracing::Span::current();
    span.record("services_from_cache", services_from_cache);
    span.record("oneshot_candidates", oneshot_types.len());
    span.record("oneshots_from_cache", oneshots_from_cache);
    span.record("timers", timer_stats.len());
    span.record("timers_from_cache", timers_from_cache);
    span.record("fetches", lookup.fetches());
    let mut machine_stats = locked_machine_stats.write().await;
    machine_stats.units.timer_persistent_units = timer_stats
        .values()
        .filter(|timer| timer.persistent)
        .count() as u64;
    machine_stats.units.timer_remain_after_elapse = timer_stats
        .values()
        .filter(|timer| timer.remain_after_elapse)
        .count() as u64;
    machine_stats.units.timer_stats = timer_stats;
    merge_service_stats(
        &mut machine_stats.units.service_stats,
        service_stats,
        discovery,
    );
    apply_oneshot_types(&mut machine_stats.units, &oneshot_types, &config.units);
    // The phase still folds into per_unit_loop_ms like its D-Bus predecessor,
    // but nothing here touches D-Bus, so the *_dbus_fetches counters stay put.
    let timings = &mut machine_stats.units.collection_timings;
    timings.per_unit_loop_ms += fetch_elapsed_ms;
    timings.varlink_unit_list_fetches = lookup.fetches();
    timings.varlink_unit_list_ms = lookup.fetch_total().as_secs_f64() * 1000.0;
    timings.varlink_unit_list_max_ms = lookup.fetch_max().as_secs_f64() * 1000.0;
    timings.varlink_service_cache_hits = services_from_cache;
    Ok(())
}

/// Sum per-type counts as a fallback total for systemd versions whose metrics
/// lack `UnitsTotal`. Mirrors what the D-Bus path computes as `units.len()`,
/// except unmapped types (e.g. swap) are missed.
fn sum_units_by_type(stats: &SystemdUnitStats) -> u64 {
    stats.automount_units
        + stats.device_units
        + stats.mount_units
        + stats.path_units
        + stats.scope_units
        + stats.service_units
        + stats.slice_units
        + stats.socket_units
        + stats.target_units
        + stats.timer_units
}

pub async fn get_unit_stats(
    config: &crate::config::Config,
    metrics: SharedMetrics,
) -> anyhow::Result<(SystemdUnitStats, UnitDiscovery)> {
    if !config.units.state_stats_allowlist.is_empty() {
        debug!(
            "Using unit state allowlist: {:?}",
            config.units.state_stats_allowlist
        );
    }

    if !config.units.state_stats_blocklist.is_empty() {
        debug!(
            "Using unit state blocklist: {:?}",
            config.units.state_stats_blocklist,
        );
    }

    let mut stats = SystemdUnitStats::default();

    // Always collect metrics to get aggregate counts (UnitsByTypeTotal, UnitsByStateTotal)
    // as well as per-unit state data when config.units.state_stats is enabled.
    let discovery = parse_metrics(&mut stats, metrics, &config.units, &config.services).await?;

    // Prefer the UnitsTotal metric when present: it is exact, including unit
    // types we do not map (e.g. swap). Fall back to summing per-type counts
    // on systemd versions whose metrics lack it.
    if stats.total_units == 0 {
        stats.total_units = sum_units_by_type(&stats);
    }

    debug!("unit stats: {:?}", stats);
    Ok((stats, discovery))
}

/// Async wrapper that can update unit stats when passed a locked struct.
///
/// `manager` is the same PID 1's `io.systemd.Manager` socket, asked for its
/// `UnitsLoadTimestamp` (see `reload_epoch`) only once the metrics stream has
/// finished. That ordering is what makes the pair a sound cache key: a
/// timestamp read before the stream could predate a reexec the stream's
/// `ReloadCount` of 0 already reflects, rebuilding last cycle's key and
/// serving stale entries. So this is its own `Describe`, not the cycle's
/// shared one, which the version and system state collectors may well have
/// sent before the stream. It is only a cache key: a failed `Describe` leaves
/// the caches on `ReloadCount` alone and never fails the collector.
pub async fn update_unit_stats(
    config: Arc<crate::config::Config>,
    locked_machine_stats: Arc<RwLock<MachineStats>>,
    metrics: SharedMetrics,
    manager: &crate::varlink::endpoint::VarlinkEndpoint,
) -> anyhow::Result<UnitDiscovery> {
    let (units_stats, mut discovery) = get_unit_stats(&config, metrics).await?;
    match crate::varlink_system::describe_runtime(manager).await {
        Ok(runtime) => discovery.units_load = UnitsLoad::from_runtime(&runtime),
        Err(err) => debug!("No UnitsLoadTimestamp for the unit caches: {err:#}"),
    }
    let mut machine_stats = locked_machine_stats.write().await;
    machine_stats.units = units_stats;
    Ok(discovery)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::time::Duration;

    #[tokio::test]
    async fn test_shared_metrics_streams_once_for_every_awaiter() {
        // PID 1 walks every unit per stream, so two collectors in one cycle
        // must land on one connection, not two.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("metrics.sock");
        let listener = tokio::net::UnixListener::bind(&path).expect("bind");
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = vec![0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
            tokio::io::AsyncWriteExt::write_all(
                &mut socket,
                b"{\"parameters\":{\"name\":\"io.systemd.Manager.UnitsTotal\",\"value\":1}}\0",
            )
            .await
            .expect("write reply");
            // Stays bound and is never accepted again: a second connection
            // would never get a reply and trip the timeout below.
            listener
        });

        let shared = shared_metrics(path.to_str().expect("utf-8 path").into());
        let (first, second) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(await_metrics(shared.clone()), await_metrics(shared))
        })
        .await
        .expect("a second stream was opened");
        let (first, second) = (first.expect("first"), second.expect("second"));
        assert_eq!(first.len(), 1);
        assert!(Arc::ptr_eq(&first, &second));
        server.await.expect("server");
    }

    #[tokio::test]
    async fn test_units_load_read_only_after_the_metrics_stream() {
        // The ReloadCount comes from the stream, so UnitsLoadTimestamp must be
        // read after it: a Describe answered first could predate a reexec the
        // stream's count of 0 already reflects, rebuilding last cycle's key.
        // The fake stream holds its reply back and records whether Describe
        // has already been asked for by then.
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().expect("tempdir");
        let metrics_path = dir.path().join("metrics.sock");
        let manager_path = dir.path().join("manager.sock");
        let metrics_listener = tokio::net::UnixListener::bind(&metrics_path).expect("bind");
        let manager_listener = tokio::net::UnixListener::bind(&manager_path).expect("bind");
        let described = Arc::new(AtomicBool::new(false));

        let describe_server = {
            let described = Arc::clone(&described);
            tokio::spawn(async move {
                let (mut socket, _) = manager_listener.accept().await.expect("accept");
                described.store(true, Ordering::SeqCst);
                let mut request = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
                tokio::io::AsyncWriteExt::write_all(
                    &mut socket,
                    b"{\"parameters\":{\"runtime\":{\"UnitsLoadTimestamp\":{\"realtime\":42,\"monotonic\":1}}}}\0",
                )
                .await
                .expect("write reply");
            })
        };
        let metrics_server = {
            let described = Arc::clone(&described);
            tokio::spawn(async move {
                let (mut socket, _) = metrics_listener.accept().await.expect("accept");
                let mut request = vec![0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut request).await;
                // Long enough for a concurrently sent Describe to connect.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let early = described.load(Ordering::SeqCst);
                tokio::io::AsyncWriteExt::write_all(
                    &mut socket,
                    b"{\"parameters\":{\"name\":\"io.systemd.Manager.ReloadCount\",\"value\":0}}\0",
                )
                .await
                .expect("write reply");
                early
            })
        };

        let stats = Arc::new(RwLock::new(MachineStats::default()));
        let discovery = tokio::time::timeout(
            Duration::from_secs(5),
            update_unit_stats(
                Arc::new(crate::config::Config::default()),
                stats,
                shared_metrics(metrics_path.to_str().expect("utf-8 path").into()),
                &manager_path.to_str().expect("utf-8 path").into(),
            ),
        )
        .await
        .expect("timed out")
        .expect("unit stats");
        assert!(
            !metrics_server.await.expect("metrics server"),
            "Describe was sent before the metrics stream finished"
        );
        describe_server.await.expect("describe server");
        assert_eq!(discovery.reload_count, Some(0));
        assert_eq!(discovery.units_load, UnitsLoad::At(42));
    }

    /// A cache key from the count alone, as when Describe is unavailable.
    fn epoch(reload_count: u64) -> Option<ReloadEpoch> {
        reload_epoch(Some(reload_count), UnitsLoad::Unknown)
    }

    fn types(names: &[(&str, bool)]) -> HashMap<String, bool> {
        names
            .iter()
            .map(|(name, is_oneshot)| (name.to_string(), *is_oneshot))
            .collect()
    }

    #[test]
    fn test_oneshot_cache_hits_while_reload_count_holds() {
        let mut cache = ReloadCache::<bool>::default();
        assert!(cache.take("host", epoch(9)).is_empty());
        cache.store("host".to_string(), epoch(9), types(&[("a.service", true)]));
        assert_eq!(cache.take("host", epoch(9)), types(&[("a.service", true)]));
    }

    #[test]
    fn test_oneshot_cache_invalidated_by_any_reload_count_change() {
        // A daemon-reload bumps the count, a daemon-reexec resets it to 0:
        // going backwards has to invalidate just the same.
        for next in [10, 0] {
            let mut cache = ReloadCache::<bool>::default();
            cache.store("host".to_string(), epoch(9), types(&[("a.service", true)]));
            assert!(cache.take("host", epoch(next)).is_empty());
        }
    }

    #[test]
    fn test_oneshot_cache_needs_a_reload_count() {
        // Nothing could invalidate the entry, so it must never be served.
        let mut cache = ReloadCache::<bool>::default();
        cache.store("host".to_string(), None, types(&[("a.service", true)]));
        assert!(cache.take("host", None).is_empty());
        cache.store("host".to_string(), epoch(1), types(&[("a.service", true)]));
        assert!(cache.take("host", None).is_empty());
    }

    #[test]
    fn test_oneshot_cache_keeps_endpoints_apart() {
        let mut cache = ReloadCache::<bool>::default();
        cache.store("host".to_string(), epoch(1), types(&[("a.service", true)]));
        assert!(cache.take("machine", epoch(1)).is_empty());
        assert!(!cache.take("host", epoch(1)).is_empty());
    }

    #[test]
    fn test_oneshot_cache_stays_bounded() {
        let mut cache = ReloadCache::<bool>::default();
        for leader in 0..MAX_CACHED_ENDPOINTS * 3 {
            cache.store(format!("machine {leader}"), epoch(1), HashMap::new());
            assert!(cache.endpoints.len() <= MAX_CACHED_ENDPOINTS);
        }
    }

    fn changes(entries: &[(&str, u64)]) -> HashMap<String, u64> {
        entries
            .iter()
            .map(|(name, usec)| (name.to_string(), *usec))
            .collect()
    }

    fn timer_stats(last_trigger_usec: u64) -> TimerStats {
        TimerStats {
            last_trigger_usec,
            ..Default::default()
        }
    }

    #[test]
    fn test_select_services_uses_real_names() {
        let load_state = |unit: &str| ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: serde_json::json!("loaded"),
            object: Some(unit.to_string()),
            fields: None,
        };
        let metrics = [
            load_state("ModemManager.service"),
            load_state("cron.service"),
            load_state("other.service"),
        ];
        // As the INI parser hands them over. The alias isn't in the stream.
        let services = HashSet::from([
            "modemmanager.service".to_string(),
            "cron.service".to_string(),
            "alias.service".to_string(),
        ]);
        assert_eq!(
            select_services(&metrics, &services),
            ["ModemManager.service", "alias.service", "cron.service"]
        );
        assert!(select_services(&metrics, &HashSet::new()).is_empty());
    }

    #[test]
    fn test_select_timers_ignores_case() {
        let names = ["MyBackup.timer".to_string(), "other.timer".to_string()];
        let lists = |allow: &[&str], block: &[&str]| crate::config::TimersConfig {
            enabled: true,
            allowlist: allow.iter().map(|name| name.to_string()).collect(),
            blocklist: block.iter().map(|name| name.to_string()).collect(),
        };
        assert_eq!(
            select_timers(&names, &lists(&["mybackup.timer"], &[])),
            ["MyBackup.timer"]
        );
        assert_eq!(
            select_timers(&names, &lists(&[], &["mybackup.timer"])),
            ["other.timer"]
        );
    }

    #[test]
    fn test_cached_timer_current_while_neither_unit_changes_state() {
        let before = changes(&[("a.timer", 100), ("a.service", 90), ("b.service", 5)]);
        let entry = CachedTimer::new("a.timer", "a.service", &before, timer_stats(100))
            .expect("both timestamps present");
        assert!(entry.is_current("a.timer", &before));
        // Another unit moving is none of this timer's business.
        let other = changes(&[("a.timer", 100), ("a.service", 90), ("b.service", 6)]);
        assert!(entry.is_current("a.timer", &other));
    }

    #[test]
    fn test_cached_timer_stale_once_either_unit_changes_state() {
        let before = changes(&[("a.timer", 100), ("a.service", 90)]);
        let entry = CachedTimer::new("a.timer", "a.service", &before, timer_stats(100))
            .expect("both timestamps present");
        // The timer fired (or re-armed), the service was started by hand, or
        // either fell out of the stream: all have to refetch.
        for after in [
            changes(&[("a.timer", 200), ("a.service", 90)]),
            changes(&[("a.timer", 100), ("a.service", 150)]),
            changes(&[("a.service", 90)]),
            changes(&[("a.timer", 100)]),
        ] {
            assert!(!entry.is_current("a.timer", &after), "{after:?}");
        }
    }

    #[test]
    fn test_cached_timer_needs_both_timestamps() {
        // Without a key nothing could ever invalidate the entry.
        let only_timer = changes(&[("a.timer", 100)]);
        assert!(CachedTimer::new("a.timer", "a.service", &only_timer, timer_stats(1)).is_none());
        let only_service = changes(&[("a.service", 90)]);
        assert!(CachedTimer::new("a.timer", "a.service", &only_service, timer_stats(1)).is_none());
    }

    #[test]
    fn test_timer_cache_invalidated_by_reload() {
        // A reload can change the timer's config without stamping either unit.
        let state = changes(&[("a.timer", 100), ("a.service", 90)]);
        let entry = CachedTimer::new("a.timer", "a.service", &state, timer_stats(100))
            .expect("both timestamps present");
        let mut cache = ReloadCache::<CachedTimer>::default();
        cache.store(
            "host".to_string(),
            epoch(3),
            HashMap::from([("a.timer".to_string(), entry.clone())]),
        );
        assert!(cache.take("host", epoch(4)).is_empty());
        cache.store(
            "host".to_string(),
            epoch(4),
            HashMap::from([("a.timer".to_string(), entry.clone())]),
        );
        assert_eq!(cache.take("host", epoch(4)).get("a.timer"), Some(&entry));
    }

    #[test]
    fn test_timer_cache_skipped_at_reload_count_zero_without_describe() {
        // A daemon-reexec from ReloadCount 0 leaves it at 0 and keeps both
        // StateChangeTimestamps, yet redraws RandomizedDelaySec. Without
        // Describe nothing else would tell the two apart.
        let state = changes(&[("a.timer", 100), ("a.service", 90)]);
        let entry = CachedTimer::new("a.timer", "a.service", &state, timer_stats(100))
            .expect("both timestamps present");
        let mut cache = ReloadCache::<CachedTimer>::default();
        cache.store(
            "host".to_string(),
            epoch(0),
            HashMap::from([("a.timer".to_string(), entry.clone())]),
        );
        assert!(cache.take("host", epoch(0)).is_empty());
        assert_eq!(reload_epoch(None, UnitsLoad::NeverReloaded), None);
        assert_eq!(reload_epoch(None, UnitsLoad::At(5)), None);
    }

    #[test]
    fn test_reload_epoch_caches_from_boot_and_sees_every_reexec() {
        // The sequence observed from systemd 263's Describe: a fresh boot
        // reports no UnitsLoadTimestamp, and every reload and reexec after it
        // sets a new one, while a reexec drops ReloadCount back to 0.
        let boot = reload_epoch(Some(0), UnitsLoad::NeverReloaded);
        let reexec_from_boot = reload_epoch(Some(0), UnitsLoad::At(1_000));
        let reload = reload_epoch(Some(1), UnitsLoad::At(2_000));
        let reexec = reload_epoch(Some(0), UnitsLoad::At(3_000));
        let reexec_again = reload_epoch(Some(0), UnitsLoad::At(4_000));
        let steps = [boot, reexec_from_boot, reload, reexec, reexec_again];
        // A host that never reloads since boot is cached all the same.
        assert!(steps.iter().all(Option::is_some));
        // ...and no step can be mistaken for the one before it.
        for pair in steps.windows(2) {
            assert_ne!(pair[0], pair[1]);
        }

        let mut cache = ReloadCache::<bool>::default();
        cache.store("host".to_string(), boot, types(&[("a.service", true)]));
        assert_eq!(cache.take("host", boot), types(&[("a.service", true)]));
        cache.store("host".to_string(), boot, types(&[("a.service", true)]));
        assert!(cache.take("host", reexec_from_boot).is_empty());
    }

    #[test]
    fn test_reload_epoch_describe_coming_and_going_invalidates() {
        // Describe failing for a cycle falls back to the count alone; that
        // key must not match one built with Describe, either way round, or a
        // reexec hidden behind the failed cycle could go unseen.
        let with_describe = reload_epoch(Some(3), UnitsLoad::At(1_000));
        let without = reload_epoch(Some(3), UnitsLoad::Unknown);
        assert!(without.is_some());
        assert_ne!(with_describe, without);
        assert_ne!(
            reload_epoch(Some(3), UnitsLoad::NeverReloaded),
            reload_epoch(Some(3), UnitsLoad::Unknown)
        );
    }

    #[test]
    fn test_units_load_from_runtime() {
        let runtime = |ts: Option<u64>| crate::varlink::manager::ManagerRuntime {
            version: None,
            system_state: None,
            units_load_timestamp: ts.map(|realtime| crate::varlink::unit::Timestamp {
                realtime: Some(realtime),
                monotonic: Some(1),
            }),
        };
        assert_eq!(
            UnitsLoad::from_runtime(&runtime(None)),
            UnitsLoad::NeverReloaded
        );
        assert_eq!(
            UnitsLoad::from_runtime(&runtime(Some(42))),
            UnitsLoad::At(42)
        );
    }

    fn service_reply() -> crate::varlink::unit::ListOutput {
        crate::varlink::unit::ListOutput {
            context: None,
            runtime: None,
        }
    }

    const MAX_AGE: Duration = Duration::from_secs(300);

    #[test]
    fn test_cached_service_current_while_state_holds() {
        let before = changes(&[("a.service", 100)]);
        let entry = CachedService::new("a.service", &before, Instant::now(), service_reply())
            .expect("timestamp present");
        assert!(entry.is_current("a.service", &before, MAX_AGE));
        // Other units moving does not matter.
        let other = changes(&[("a.service", 100), ("b.service", 7)]);
        assert!(entry.is_current("a.service", &other, MAX_AGE));
    }

    #[test]
    fn test_cached_service_stale_on_state_change_or_missing_unit() {
        let before = changes(&[("a.service", 100)]);
        let entry = CachedService::new("a.service", &before, Instant::now(), service_reply())
            .expect("timestamp present");
        assert!(!entry.is_current("a.service", &changes(&[("a.service", 101)]), MAX_AGE));
        assert!(!entry.is_current("a.service", &changes(&[]), MAX_AGE));
        assert!(
            CachedService::new("a.service", &changes(&[]), Instant::now(), service_reply())
                .is_none()
        );
    }

    #[test]
    fn test_cached_service_stale_past_max_age() {
        let state = changes(&[("a.service", 100)]);
        let Some(old) = Instant::now().checked_sub(Duration::from_secs(301)) else {
            // Monotonic clock younger than the max age (fresh boot): nothing
            // to test against.
            return;
        };
        let entry =
            CachedService::new("a.service", &state, old, service_reply()).expect("timestamp");
        assert!(!entry.is_current("a.service", &state, MAX_AGE));
        assert!(entry.is_current("a.service", &state, Duration::from_secs(3600)));
        // Max age 0 never serves anything, even a reply fetched just now.
        let fresh = CachedService::new("a.service", &state, Instant::now(), service_reply())
            .expect("timestamp");
        assert!(!fresh.is_current("a.service", &state, Duration::ZERO));
    }

    #[test]
    fn test_service_cache_invalidated_by_reload_and_skipped_at_zero() {
        let state = changes(&[("a.service", 100)]);
        let entry = || {
            HashMap::from([(
                "a.service".to_string(),
                CachedService::new("a.service", &state, Instant::now(), service_reply())
                    .expect("timestamp"),
            )])
        };
        let mut cache = ReloadCache::<CachedService>::default();
        cache.store("host".to_string(), epoch(3), entry());
        assert!(cache.take("host", epoch(3)).contains_key("a.service"));
        cache.store("host".to_string(), epoch(3), entry());
        assert!(cache.take("host", epoch(4)).is_empty());
        cache.store("host".to_string(), epoch(0), entry());
        assert!(cache.take("host", epoch(0)).is_empty());
    }

    #[test]
    fn test_merge_service_stats_prefers_metrics_per_field() {
        let reply = |nrestarts, status_errno| crate::units::ServiceStats {
            nrestarts,
            status_errno,
            restart_usec: 100,
            ..Default::default()
        };
        let detailed = HashMap::from([
            ("both.service".to_string(), reply(1, 9)),
            ("restarts.service".to_string(), reply(1, 9)),
            ("neither.service".to_string(), reply(1, 9)),
        ]);
        let discovery = UnitDiscovery {
            nrestarts: HashMap::from([
                ("both.service".to_string(), 5),
                ("restarts.service".to_string(), 0),
            ]),
            status_errno: HashMap::from([("both.service".to_string(), 0)]),
            ..Default::default()
        };
        let mut existing = HashMap::new();
        merge_service_stats(&mut existing, detailed, &discovery);
        let got = |name: &str| {
            let stats = &existing[name];
            (stats.nrestarts, stats.status_errno, stats.restart_usec)
        };
        // A metric value wins even at 0; a missing one leaves the reply's.
        assert_eq!(got("both.service"), (5, 0, 100));
        assert_eq!(got("restarts.service"), (0, 9, 100));
        assert_eq!(got("neither.service"), (1, 9, 100));
    }

    #[test]
    fn test_service_cache_hit_keeps_original_fetch_time() {
        let state = changes(&[("a.service", 100)]);
        let Some(fetched_at) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        let mut known = HashMap::from([(
            "a.service".to_string(),
            CachedService::new("a.service", &state, fetched_at, service_reply())
                .expect("timestamp"),
        )]);
        let hit =
            take_current_service(&mut known, "a.service", &state, MAX_AGE).expect("still current");
        assert_eq!(hit.fetched_at, fetched_at);
        // Stored back the way apply_unit_details does it: same fetch time,
        // so repeated hits age out at fetched_at + max age.
        let restored =
            CachedService::new("a.service", &state, hit.fetched_at, hit.output).expect("timestamp");
        assert_eq!(restored.fetched_at, fetched_at);
        assert!(!restored.is_current("a.service", &state, Duration::from_secs(30)));
        // A miss hands nothing back and leaves nothing behind.
        assert!(take_current_service(&mut known, "a.service", &state, MAX_AGE).is_none());
    }

    #[test]
    fn test_parse_metrics_service_values_for_merge() {
        let metric = |name: &str, object: &str, value: serde_json::Value| ListOutput {
            name: format!("io.systemd.Manager.{name}"),
            value,
            object: Some(object.to_string()),
            fields: None,
        };
        let metrics = vec![
            metric("NRestarts", "a.service", int_value(3)),
            metric("StatusErrno", "a.service", int_value(0)),
            metric("NRestarts", "b.service", int_value(-1)),
            metric("StatusErrno", "b.service", empty_value()),
            metric("NRestarts", "untracked.service", int_value(7)),
        ];
        let shared = futures_util::future::ready(Ok(Arc::new(metrics)))
            .boxed()
            .shared();
        let services = HashSet::from(["a.service".to_string(), "b.service".to_string()]);
        let discovery = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(parse_metrics(
                &mut SystemdUnitStats::default(),
                shared,
                &default_units_config(),
                &services,
            ))
            .expect("parse");
        assert_eq!(
            discovery.nrestarts,
            HashMap::from([("a.service".to_string(), 3)])
        );
        assert_eq!(
            discovery.status_errno,
            HashMap::from([("a.service".to_string(), 0)])
        );
    }

    #[tokio::test]
    async fn test_parse_metrics_collects_state_changes_regardless_of_gating() {
        let metric = |object: &str, value: i64| ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: int_value(value),
            object: Some(object.to_string()),
            fields: None,
        };
        let shared: SharedMetrics = futures_util::future::ready(Ok(Arc::new(vec![
            metric("a.timer", 100),
            metric("a.service", 90),
        ])))
        .boxed()
        .shared();
        // They are cache keys, so turning off the time-in-state output must not
        // turn off timer caching with it.
        let mut config = default_units_config();
        config.state_stats = false;
        let discovery = parse_metrics(
            &mut SystemdUnitStats::default(),
            shared,
            &config,
            &HashSet::new(),
        )
        .await
        .expect("parse");
        assert_eq!(
            discovery.state_changes,
            changes(&[("a.timer", 100), ("a.service", 90)])
        );
        assert_eq!(discovery.timer_names, vec!["a.timer".to_string()]);
    }

    #[tokio::test]
    async fn test_shared_metrics_failure_reaches_every_awaiter() {
        // Each reader falls back on its own, so an error has to reach them all.
        let shared = shared_metrics("/nonexistent/io.systemd.Manager".into());
        let (first, second) = tokio::join!(await_metrics(shared.clone()), await_metrics(shared));
        assert!(first.is_err());
        assert!(second.is_err());
    }

    fn string_value(s: &str) -> serde_json::Value {
        serde_json::json!(s)
    }

    fn int_value(i: i64) -> serde_json::Value {
        serde_json::json!(i)
    }

    fn empty_value() -> serde_json::Value {
        serde_json::Value::Null
    }

    fn default_units_config() -> crate::config::UnitsConfig {
        crate::config::UnitsConfig {
            enabled: true,
            state_stats: true,
            state_stats_allowlist: HashSet::new(),
            state_stats_blocklist: HashSet::new(),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_parse_one_metric_unit_active_state() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        let metric = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("my-service.service".to_string()),
            fields: None,
        };

        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");

        assert_eq!(
            stats
                .unit_states
                .get("my-service.service")
                .expect("my-service.service should have a unit_states entry")
                .active_state,
            SystemdUnitActiveState::active
        );
    }

    #[tokio::test]
    async fn test_parse_one_metric_unit_load_state() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // systemd sends "not-found" with a hyphen over both D-Bus and varlink;
        // parse_metric_enum must normalize it to "not_found" before enum parsing.
        let metric = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("not-found"),
            object: Some("missing.service".to_string()),
            fields: None,
        };

        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");

        assert_eq!(
            stats
                .unit_states
                .get("missing.service")
                .expect("missing.service should have a unit_states entry")
                .load_state,
            SystemdUnitLoadState::not_found
        );
    }

    #[test]
    fn test_parse_one_metric_nrestarts() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();
        // NRestarts is tracked per the [services] list, mirroring the D-Bus path.
        let services = HashSet::from(["my-service.service".to_string()]);

        let metric = ListOutput {
            name: "io.systemd.Manager.NRestarts".to_string(),
            value: int_value(5),
            object: Some("my-service.service".to_string()),
            fields: None,
        };

        parse_one_metric(&mut stats, &metric, &config, &services, false)
            .expect("metric should parse successfully");

        assert_eq!(
            stats
                .service_stats
                .get("my-service.service")
                .expect("my-service.service should have a service_stats entry")
                .nrestarts,
            5
        );

        // Units outside [services] get no service_stats entry even with data present.
        let other_metric = ListOutput {
            name: "io.systemd.Manager.NRestarts".to_string(),
            value: int_value(7),
            object: Some("other.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &other_metric, &config, &services, false)
            .expect("other_metric should parse successfully");
        assert!(!stats.service_stats.contains_key("other.service"));
    }

    #[test]
    fn test_parse_one_metric_status_errno() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();
        let services = HashSet::from(["my-service.service".to_string()]);

        // A service reporting EACCES via sd_notify's ERRNO=13, as seen live.
        let metric = ListOutput {
            name: "io.systemd.Manager.StatusErrno".to_string(),
            value: int_value(13),
            object: Some("my-service.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric, &config, &services, false)
            .expect("metric should parse successfully");
        assert_eq!(
            stats
                .service_stats
                .get("my-service.service")
                .expect("my-service.service should have a service_stats entry")
                .status_errno,
            13
        );

        // Out of i32 range: warn and leave the previous value alone rather than
        // wrapping, since the metric is serialized unsigned.
        let out_of_range = ListOutput {
            name: "io.systemd.Manager.StatusErrno".to_string(),
            value: int_value(i64::from(i32::MAX) + 1),
            object: Some("my-service.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &out_of_range, &config, &services, false)
            .expect("out_of_range should parse successfully");
        assert_eq!(
            stats
                .service_stats
                .get("my-service.service")
                .expect("my-service.service should have a service_stats entry")
                .status_errno,
            13
        );

        // Units outside [services] get no service_stats entry even with data present.
        let other_metric = ListOutput {
            name: "io.systemd.Manager.StatusErrno".to_string(),
            value: int_value(1),
            object: Some("other.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &other_metric, &config, &services, false)
            .expect("other_metric should parse successfully");
        assert!(!stats.service_stats.contains_key("other.service"));
    }

    #[tokio::test]
    async fn test_parse_aggregated_metrics() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // Test UnitsByTypeTotal
        let type_metric = ListOutput {
            name: "io.systemd.Manager.UnitsByTypeTotal".to_string(),
            value: int_value(42),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "type".to_string(),
                serde_json::json!("service"),
            )])),
        };
        parse_one_metric(&mut stats, &type_metric, &config, &HashSet::new(), false)
            .expect("type_metric should parse successfully");
        assert_eq!(stats.service_units, 42);

        // Test UnitsByStateTotal
        let state_metric = ListOutput {
            name: "io.systemd.Manager.UnitsByStateTotal".to_string(),
            value: int_value(10),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "state".to_string(),
                serde_json::json!("active"),
            )])),
        };
        parse_one_metric(&mut stats, &state_metric, &config, &HashSet::new(), false)
            .expect("state_metric should parse successfully");
        assert_eq!(stats.active_units, 10);

        // Test UnitsByStateTotal with activating state
        let activating_metric = ListOutput {
            name: "io.systemd.Manager.UnitsByStateTotal".to_string(),
            value: int_value(1),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "state".to_string(),
                serde_json::json!("activating"),
            )])),
        };
        parse_one_metric(
            &mut stats,
            &activating_metric,
            &config,
            &HashSet::new(),
            false,
        )
        .expect("activating_metric should parse successfully");
        assert_eq!(stats.activating_units, 1);

        // Test JobsQueued
        let jobs_metric = ListOutput {
            name: "io.systemd.Manager.JobsQueued".to_string(),
            value: int_value(3),
            object: None,
            fields: None,
        };
        parse_one_metric(&mut stats, &jobs_metric, &config, &HashSet::new(), false)
            .expect("jobs_metric should parse successfully");
        assert_eq!(stats.jobs_queued, 3);

        // Test UnitsTotal
        let total_metric = ListOutput {
            name: "io.systemd.Manager.UnitsTotal".to_string(),
            value: int_value(196),
            object: None,
            fields: None,
        };
        parse_one_metric(&mut stats, &total_metric, &config, &HashSet::new(), false)
            .expect("total_metric should parse successfully");
        assert_eq!(stats.total_units, 196);
    }

    #[test]
    fn test_require_unit_context_rejects_pre_v261_replies() {
        use crate::varlink::unit::{
            ListOutput as UnitListOutput, ServiceContext, TimerContext, UnitContext,
        };

        // systemd v258-v260 answer Unit.List successfully but omit the
        // per-type context sections, so a reply that parses fine still carries
        // nothing we can map. CI only ever runs Rawhide, so this shape cannot
        // be reached there and has to be pinned here instead.
        let bare = UnitListOutput {
            context: Some(UnitContext {
                service: None,
                exec: None,
                timer: None,
            }),
            runtime: None,
        };
        assert!(require_unit_context("foo.service", &bare).is_err());
        // Timers need the same guard: without it a v260 host with timers
        // enabled and no [services] would report every timer as all zeroes
        // and never fall back.
        assert!(require_unit_context("foo.timer", &bare).is_err());
        // Nothing at all is equally unusable.
        let empty = UnitListOutput {
            context: None,
            runtime: None,
        };
        assert!(require_unit_context("foo.service", &empty).is_err());
        assert!(require_unit_context("foo.timer", &empty).is_err());

        // v261+ replies pass.
        let with_service = UnitListOutput {
            context: Some(UnitContext {
                service: Some(ServiceContext {
                    r#type: Some("simple".to_string()),
                    restart_usec: None,
                    watchdog_usec: None,
                }),
                exec: None,
                timer: None,
            }),
            runtime: None,
        };
        assert!(require_unit_context("foo.service", &with_service).is_ok());
        let with_timer = UnitListOutput {
            context: Some(UnitContext {
                service: None,
                exec: None,
                timer: Some(TimerContext {
                    unit: Some("foo.service".to_string()),
                    accuracy_usec: Some(60_000_000),
                    randomized_delay_usec: None,
                    fixed_random_delay: None,
                    persistent: None,
                    remain_after_elapse: None,
                }),
            }),
            runtime: None,
        };
        assert!(require_unit_context("foo.timer", &with_timer).is_ok());

        // A type monitord does not map is a config mistake, not an old
        // systemd, so it must not trigger a version fallback.
        assert!(require_unit_context("foo.socket", &bare).is_ok());
    }

    #[test]
    fn test_sum_units_by_type_fallback() {
        // The fallback sums mapped per-type counts; unmapped types like swap
        // are missed, which is why the UnitsTotal metric is preferred.
        let stats = SystemdUnitStats {
            service_units: 86,
            timer_units: 2,
            ..Default::default()
        };
        assert_eq!(sum_units_by_type(&stats), 88);
        assert_eq!(sum_units_by_type(&SystemdUnitStats::default()), 0);
    }

    #[test]
    fn test_state_change_timestamp_sets_time_in_state() {
        let mut stats = SystemdUnitStats::default();
        let mut config = default_units_config();
        config.state_stats_time_in_state = true;
        let now_usec = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("test clock should work")
            .as_secs()
            * 1_000_000;
        let metric = ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: int_value((now_usec - 5_000_000) as i64),
            object: Some("test.service".to_string()),
            fields: None,
        };

        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("timestamp metric should parse successfully");

        let elapsed = stats
            .unit_states
            .get("test.service")
            .expect("test.service should have a unit_states entry")
            .time_in_state_usecs
            .expect("time in state should be set");
        assert!(
            (5_000_000..6_000_000).contains(&elapsed),
            "expected ~5s in state, got {}us",
            elapsed
        );
    }

    #[test]
    fn test_state_change_timestamp_zero_stays_unknown() {
        // 0 means no state change has occurred: no entry is created for the
        // timestamp alone, so no bogus huge elapsed time is ever reported.
        // (In practice the Active/LoadState arms create the entry with
        // time_in_state_usecs left as None.)
        let mut stats = SystemdUnitStats::default();
        let mut config = default_units_config();
        config.state_stats_time_in_state = true;
        let metric = ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: int_value(0),
            object: Some("test.service".to_string()),
            fields: None,
        };

        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("zero timestamp should parse successfully");

        assert!(!stats.unit_states.contains_key("test.service"));
    }

    #[test]
    fn test_state_change_timestamp_respects_gating() {
        let metric = ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: int_value(1_700_000_000_000_000),
            object: Some("test.service".to_string()),
            fields: None,
        };

        // Disabled via state_stats_time_in_state.
        let mut config = default_units_config();
        config.state_stats_time_in_state = false;
        let mut stats = SystemdUnitStats::default();
        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");
        assert!(!stats.unit_states.contains_key("test.service"));

        // Disabled via state_stats.
        let mut config = default_units_config();
        config.state_stats = false;
        let mut stats = SystemdUnitStats::default();
        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");
        assert!(!stats.unit_states.contains_key("test.service"));

        // Excluded via blocklist.
        let mut config = default_units_config();
        config.state_stats_blocklist = HashSet::from(["test.service".to_string()]);
        let mut stats = SystemdUnitStats::default();
        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");
        assert!(!stats.unit_states.contains_key("test.service"));

        // Negative and non-integer values are skipped, not stored. Tracking
        // must be enabled here so these calls reach validation instead of
        // returning at the gating checks above.
        let mut config = default_units_config();
        config.state_stats_time_in_state = true;
        let mut stats = SystemdUnitStats::default();
        let negative = ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: int_value(-1),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &negative, &config, &HashSet::new(), false)
            .expect("negative timestamp should parse successfully");
        let null_value = ListOutput {
            name: "io.systemd.Manager.StateChangeTimestamp".to_string(),
            value: empty_value(),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &null_value, &config, &HashSet::new(), false)
            .expect("null timestamp should parse successfully");
        assert!(!stats.unit_states.contains_key("test.service"));
    }

    #[tokio::test]
    async fn test_parse_multiple_units() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        let metrics = vec![
            ListOutput {
                name: "io.systemd.Manager.UnitActiveState".to_string(),
                value: string_value("active"),
                object: Some("service1.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("loaded"),
                object: Some("service1.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitActiveState".to_string(),
                value: string_value("failed"),
                object: Some("service-2.service".to_string()),
                fields: None,
            },
        ];

        for metric in metrics {
            parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
                .expect("metric should parse successfully");
        }

        assert_eq!(stats.unit_states.len(), 2);
        assert_eq!(
            stats
                .unit_states
                .get("service1.service")
                .expect("service1.service should have a unit_states entry")
                .active_state,
            SystemdUnitActiveState::active
        );
        assert_eq!(
            stats
                .unit_states
                .get("service1.service")
                .expect("service1.service should have a unit_states entry")
                .load_state,
            SystemdUnitLoadState::loaded
        );
        assert_eq!(
            stats
                .unit_states
                .get("service-2.service")
                .expect("service-2.service should have a unit_states entry")
                .active_state,
            SystemdUnitActiveState::failed
        );
    }

    #[test]
    fn test_parse_unknown_and_missing_values() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // Unknown active state is skipped (not silently defaulted)
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("invalid_state"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");
        assert!(
            !stats.unit_states.contains_key("test.service"),
            "invalid state should be skipped"
        );

        // Missing nrestarts value (null) is skipped. The service must be in
        // [services] so the null-value path (not the gating) is what skips it.
        let metric2 = ListOutput {
            name: "io.systemd.Manager.NRestarts".to_string(),
            value: empty_value(),
            object: Some("test2.service".to_string()),
            fields: None,
        };
        let services = HashSet::from(["test2.service".to_string()]);
        parse_one_metric(&mut stats, &metric2, &config, &services, false)
            .expect("metric2 should parse successfully");
        assert!(
            !stats.service_stats.contains_key("test2.service"),
            "null value should be skipped"
        );
    }

    #[tokio::test]
    async fn test_parse_edge_cases() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // Unknown unit type is ignored gracefully
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitsByTypeTotal".to_string(),
            value: int_value(999),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "type".to_string(),
                serde_json::json!("unknown_type"),
            )])),
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");
        assert_eq!(stats.service_units, 0);

        // Metric with no fields is handled gracefully
        let metric2 = ListOutput {
            name: "io.systemd.Manager.UnitsByTypeTotal".to_string(),
            value: int_value(42),
            object: None,
            fields: None,
        };
        parse_one_metric(&mut stats, &metric2, &config, &HashSet::new(), false)
            .expect("metric2 should parse successfully");

        // Non-string field value is ignored
        let metric3 = ListOutput {
            name: "io.systemd.Manager.UnitsByTypeTotal".to_string(),
            value: int_value(42),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "type".to_string(),
                serde_json::json!(123),
            )])),
        };
        parse_one_metric(&mut stats, &metric3, &config, &HashSet::new(), false)
            .expect("metric3 should parse successfully");

        // Unhandled metric name is ignored
        let metric4 = ListOutput {
            name: "io.systemd.Manager.UnknownMetric".to_string(),
            value: int_value(999),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric4, &config, &HashSet::new(), false)
            .expect("metric4 should parse successfully");
    }

    #[test]
    fn test_state_stats_disabled_skips_unit_states_only() {
        // When state_stats=false, UnitActiveState / UnitLoadState are skipped so
        // unit_states remains empty. NRestarts follows the [services] list
        // instead (like the D-Bus path) and is unaffected by state_stats.
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: false,
            state_stats_allowlist: HashSet::new(),
            state_stats_blocklist: HashSet::new(),
            state_stats_time_in_state: true,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };
        let services = HashSet::from(["test.service".to_string()]);
        let mut stats = SystemdUnitStats::default();

        let active_state_metric = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &active_state_metric, &config, &services, false)
            .expect("active_state_metric should parse successfully");

        let load_state_metric = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("loaded"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &load_state_metric, &config, &services, false)
            .expect("load_state_metric should parse successfully");

        let nrestarts_metric = ListOutput {
            name: "io.systemd.Manager.NRestarts".to_string(),
            value: int_value(3),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &nrestarts_metric, &config, &services, false)
            .expect("nrestarts_metric should parse successfully");

        // Per-unit state data must be absent when state_stats=false, but the
        // [services]-listed unit still gets its restart count.
        assert_eq!(stats.unit_states.len(), 0);
        assert_eq!(
            stats
                .service_stats
                .get("test.service")
                .expect("test.service should have a service_stats entry")
                .nrestarts,
            3
        );

        // But aggregate type/state counts must still be processed (they are not gated on state_stats)
        let type_metric = ListOutput {
            name: "io.systemd.Manager.UnitsByTypeTotal".to_string(),
            value: int_value(10),
            object: None,
            fields: Some(std::collections::HashMap::from([(
                "type".to_string(),
                serde_json::json!("service"),
            )])),
        };
        parse_one_metric(&mut stats, &type_metric, &config, &HashSet::new(), false)
            .expect("type_metric should parse successfully");
        assert_eq!(stats.service_units, 10);
    }

    #[test]
    fn test_parse_metric_enum() {
        let metric_active = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        assert_eq!(
            parse_metric_enum::<SystemdUnitActiveState>(&metric_active),
            Some(SystemdUnitActiveState::active)
        );

        let metric_loaded = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("loaded"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        assert_eq!(
            parse_metric_enum::<SystemdUnitLoadState>(&metric_loaded),
            Some(SystemdUnitLoadState::loaded)
        );

        // Invalid value returns None
        let metric_invalid = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("invalid"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        assert_eq!(
            parse_metric_enum::<SystemdUnitActiveState>(&metric_invalid),
            None
        );

        // Null value returns None
        let metric_empty = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: empty_value(),
            object: Some("test.service".to_string()),
            fields: None,
        };
        assert_eq!(
            parse_metric_enum::<SystemdUnitActiveState>(&metric_empty),
            None
        );
    }

    #[test]
    fn test_parse_metric_enum_all_states() {
        // Test all active states
        let active_states = vec![
            ("active", SystemdUnitActiveState::active),
            ("reloading", SystemdUnitActiveState::reloading),
            ("inactive", SystemdUnitActiveState::inactive),
            ("failed", SystemdUnitActiveState::failed),
            ("activating", SystemdUnitActiveState::activating),
            ("deactivating", SystemdUnitActiveState::deactivating),
        ];

        for (state_str, expected) in active_states {
            let metric = ListOutput {
                name: "io.systemd.Manager.UnitActiveState".to_string(),
                value: string_value(state_str),
                object: Some("test.service".to_string()),
                fields: None,
            };
            assert_eq!(
                parse_metric_enum::<SystemdUnitActiveState>(&metric),
                Some(expected)
            );
        }

        // Test all load states
        let load_states = vec![
            ("loaded", SystemdUnitLoadState::loaded),
            ("error", SystemdUnitLoadState::error),
            ("masked", SystemdUnitLoadState::masked),
            ("not_found", SystemdUnitLoadState::not_found),
        ];

        for (state_str, expected) in load_states {
            let metric = ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value(state_str),
                object: Some("test.service".to_string()),
                fields: None,
            };
            assert_eq!(
                parse_metric_enum::<SystemdUnitLoadState>(&metric),
                Some(expected)
            );
        }
    }

    #[tokio::test]
    async fn test_parse_state_updates() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // Parse initial state
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("inactive"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");
        assert_eq!(
            stats
                .unit_states
                .get("test.service")
                .expect("test.service should have a unit_states entry")
                .active_state,
            SystemdUnitActiveState::inactive
        );

        // Update to active state
        let metric2 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("test.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric2, &config, &HashSet::new(), false)
            .expect("metric2 should parse successfully");
        assert_eq!(
            stats
                .unit_states
                .get("test.service")
                .expect("test.service should have a unit_states entry")
                .active_state,
            SystemdUnitActiveState::active
        );
    }

    #[tokio::test]
    async fn test_unhealthy_computed() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        // Set active state to failed
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("failed"),
            object: Some("broken.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");

        // Set load state to loaded
        let metric2 = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("loaded"),
            object: Some("broken.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric2, &config, &HashSet::new(), false)
            .expect("metric2 should parse successfully");

        // Should be unhealthy: loaded + failed
        assert!(
            stats
                .unit_states
                .get("broken.service")
                .expect("broken.service should have a unit_states entry")
                .unhealthy
        );

        // Set active state to active
        let metric3 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("healthy.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric3, &config, &HashSet::new(), false)
            .expect("metric3 should parse successfully");

        // Set load state to loaded
        let metric4 = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("loaded"),
            object: Some("healthy.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric4, &config, &HashSet::new(), false)
            .expect("metric4 should parse successfully");

        // Should be healthy: loaded + active
        assert!(
            !stats
                .unit_states
                .get("healthy.service")
                .expect("healthy.service should have a unit_states entry")
                .unhealthy
        );
    }

    #[test]
    fn test_oneshot_inactive_service_is_candidate() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();
        let metrics = vec![
            ListOutput {
                name: "io.systemd.Manager.UnitActiveState".to_string(),
                value: string_value("inactive"),
                object: Some("done.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("loaded"),
                object: Some("done.service".to_string()),
                fields: None,
            },
        ];

        for metric in &metrics {
            parse_one_metric(&mut stats, metric, &config, &HashSet::new(), false)
                .expect("metric should parse successfully");
        }

        assert_eq!(
            select_oneshot_candidates(&stats, &config),
            vec!["done.service".to_string()]
        );
    }

    #[test]
    fn test_oneshot_candidate_selection_skips_non_candidates() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();
        // Active service: healthy already, no type lookup needed.
        stats.unit_states.insert(
            "running.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::active,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: false,
                time_in_state_usecs: None,
            },
        );
        // Non-service unit: service type does not apply.
        stats.unit_states.insert(
            "waiting.timer".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );
        // Masked service: never unhealthy, no type lookup needed.
        stats.unit_states.insert(
            "masked.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::masked,
                unhealthy: false,
                time_in_state_usecs: None,
            },
        );
        // The only real candidate.
        stats.unit_states.insert(
            "done.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );

        assert_eq!(
            select_oneshot_candidates(&stats, &config),
            vec!["done.service".to_string()]
        );
    }

    #[test]
    fn test_oneshot_override_marks_oneshot_healthy() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();
        stats.unit_states.insert(
            "done.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );
        stats.unit_states.insert(
            "simple.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );
        // failed.service has no type entry (lookup failed): stays unhealthy.
        stats.unit_states.insert(
            "failed.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );
        let types = std::collections::HashMap::from([
            ("done.service".to_string(), true),
            ("simple.service".to_string(), false),
        ]);

        apply_oneshot_types(&mut stats, &types, &config);

        assert!(
            !stats
                .unit_states
                .get("done.service")
                .expect("done.service should have a unit_states entry")
                .unhealthy
        );
        assert!(
            stats
                .unit_states
                .get("simple.service")
                .expect("simple.service should have a unit_states entry")
                .unhealthy
        );
        assert!(
            stats
                .unit_states
                .get("failed.service")
                .expect("failed.service should have a unit_states entry")
                .unhealthy
        );
    }

    #[test]
    fn test_oneshot_override_can_be_disabled() {
        let mut stats = SystemdUnitStats::default();
        let mut config = default_units_config();
        config.ignore_inactive_oneshot_services = false;
        stats.unit_states.insert(
            "done.service".to_string(),
            crate::units::UnitStates {
                active_state: SystemdUnitActiveState::inactive,
                load_state: SystemdUnitLoadState::loaded,
                unhealthy: true,
                time_in_state_usecs: None,
            },
        );

        assert!(select_oneshot_candidates(&stats, &config).is_empty());

        let types = std::collections::HashMap::from([("done.service".to_string(), true)]);
        apply_oneshot_types(&mut stats, &types, &config);

        assert!(
            stats
                .unit_states
                .get("done.service")
                .expect("done.service should have a unit_states entry")
                .unhealthy
        );
    }

    #[tokio::test]
    async fn test_allowlist_filtering() {
        let mut stats = SystemdUnitStats::default();
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: true,
            state_stats_allowlist: HashSet::from(["allowed.service".to_string()]),
            state_stats_blocklist: HashSet::new(),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };

        // Allowed unit should be tracked
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("allowed.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");
        assert!(stats.unit_states.contains_key("allowed.service"));

        // Non-allowed unit should be skipped
        let metric2 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("not-allowed.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric2, &config, &HashSet::new(), false)
            .expect("metric2 should parse successfully");
        assert!(!stats.unit_states.contains_key("not-allowed.service"));
    }

    #[tokio::test]
    async fn test_blocklist_filtering() {
        let mut stats = SystemdUnitStats::default();
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: true,
            state_stats_allowlist: HashSet::new(),
            state_stats_blocklist: HashSet::from(["blocked.service".to_string()]),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };

        // Blocked unit should be skipped
        let metric1 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("blocked.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric1, &config, &HashSet::new(), false)
            .expect("metric1 should parse successfully");
        assert!(!stats.unit_states.contains_key("blocked.service"));

        // Non-blocked unit should be tracked
        let metric2 = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("ok.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric2, &config, &HashSet::new(), false)
            .expect("metric2 should parse successfully");
        assert!(stats.unit_states.contains_key("ok.service"));
    }

    #[tokio::test]
    async fn test_blocklist_overrides_allowlist() {
        let mut stats = SystemdUnitStats::default();
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: true,
            state_stats_allowlist: HashSet::from(["both.service".to_string()]),
            state_stats_blocklist: HashSet::from(["both.service".to_string()]),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };

        // Unit in both lists should be blocked (blocklist takes priority)
        let metric = ListOutput {
            name: "io.systemd.Manager.UnitActiveState".to_string(),
            value: string_value("active"),
            object: Some("both.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), false)
            .expect("metric should parse successfully");
        assert!(!stats.unit_states.contains_key("both.service"));
    }

    #[test]
    fn test_load_state_counts_bypass_allowlist() {
        // Counting path used when UnitsByLoadStateTotal is absent (systemd v260):
        // loaded_units/masked_units/not_found_units must be counted for every unit,
        // regardless of the state_stats allowlist (matching D-Bus parse_unit() behaviour).
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: true,
            // Only "allowed.service" is in the allowlist
            state_stats_allowlist: HashSet::from(["allowed.service".to_string()]),
            state_stats_blocklist: HashSet::new(),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };
        let mut stats = SystemdUnitStats::default();

        let metrics = vec![
            // allowed unit → counts AND stored in unit_states
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("loaded"),
                object: Some("allowed.service".to_string()),
                fields: None,
            },
            // non-allowed unit → only counted, NOT stored in unit_states
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("loaded"),
                object: Some("other.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("not-found"), // systemd sends hyphenated form over the wire
                object: Some("missing.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("masked"),
                object: Some("masked.service".to_string()),
                fields: None,
            },
        ];
        for m in metrics {
            parse_one_metric(&mut stats, &m, &config, &HashSet::new(), false)
                .expect("m should parse successfully");
        }

        // Aggregate counts include ALL units regardless of allowlist
        assert_eq!(stats.loaded_units, 2);
        assert_eq!(stats.not_found_units, 1);
        assert_eq!(stats.masked_units, 1);
        // per-unit state only tracked for the allowed unit
        assert_eq!(stats.unit_states.len(), 1);
        assert!(stats.unit_states.contains_key("allowed.service"));
    }

    #[test]
    fn test_load_state_counts_when_state_stats_disabled() {
        // Even when state_stats=false, aggregate load state counts must be populated.
        let config = crate::config::UnitsConfig {
            enabled: true,
            state_stats: false,
            state_stats_allowlist: HashSet::new(),
            state_stats_blocklist: HashSet::new(),
            state_stats_time_in_state: false,
            ignore_inactive_oneshot_services: true,
            unit_files: true,
            ..Default::default()
        };
        let mut stats = SystemdUnitStats::default();

        let metrics = vec![
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("loaded"),
                object: Some("svc1.service".to_string()),
                fields: None,
            },
            ListOutput {
                name: "io.systemd.Manager.UnitLoadState".to_string(),
                value: string_value("not-found"), // systemd sends hyphenated form over the wire
                object: Some("svc2.service".to_string()),
                fields: None,
            },
        ];
        for m in metrics {
            parse_one_metric(&mut stats, &m, &config, &HashSet::new(), false)
                .expect("m should parse successfully");
        }

        assert_eq!(stats.loaded_units, 1);
        assert_eq!(stats.not_found_units, 1);
        // No per-unit state tracking when state_stats=false
        assert_eq!(stats.unit_states.len(), 0);
    }

    #[test]
    fn test_units_by_load_state_total() {
        let mut stats = SystemdUnitStats::default();
        let config = default_units_config();

        let totals = [
            ("loaded", 191),
            ("not-found", 6),
            ("masked", 2),
            ("stub", 3),
        ];
        for (load_state, count) in totals {
            let metric = ListOutput {
                name: "io.systemd.Manager.UnitsByLoadStateTotal".to_string(),
                value: int_value(count),
                object: None,
                fields: Some(std::collections::HashMap::from([(
                    "load_state".to_string(),
                    serde_json::json!(load_state),
                )])),
            };
            parse_one_metric(&mut stats, &metric, &config, &HashSet::new(), true)
                .expect("load state total should parse successfully");
        }

        assert_eq!(stats.loaded_units, 191);
        assert_eq!(stats.not_found_units, 6);
        assert_eq!(stats.masked_units, 2);

        // Per-unit metrics must not add to the totals once the aggregate is in
        // play, but per-unit state tracking carries on as before.
        let per_unit = ListOutput {
            name: "io.systemd.Manager.UnitLoadState".to_string(),
            value: string_value("loaded"),
            object: Some("my-service.service".to_string()),
            fields: None,
        };
        parse_one_metric(&mut stats, &per_unit, &config, &HashSet::new(), true)
            .expect("per-unit load state should parse successfully");

        assert_eq!(stats.loaded_units, 191);
        assert_eq!(
            stats
                .unit_states
                .get("my-service.service")
                .expect("my-service.service should have a unit_states entry")
                .load_state,
            SystemdUnitLoadState::loaded
        );
    }
}
