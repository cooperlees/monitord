//! Cache for results that mostly change when PID 1 reloads its units.
//!
//! Kept in memory, for daemon mode and library users that call `stat_collector`
//! once per scrape, and on disk, for one-shot runs from a timer.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tracing::debug;

use crate::varlink_units::UnitsLoad;

/// Everything that has to be unchanged for a cached result to be reused.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Key<C> {
    boot_id: Option<String>,
    units_load: UnitsLoad,
    /// The settings the result depends on
    config: C,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Entry<C, S> {
    key: Key<C>,
    /// Wall clock seconds, as the disk copy outlives the process
    collected_at_secs: u64,
    stats: S,
}

/// The in-memory copy. Has to be a static, as library users call
/// `stat_collector` once per scrape so nothing that call owns outlives a cycle.
pub(crate) type Memory<C, S> = Mutex<Option<Entry<C, S>>>;

/// Where a collector's cache lives and how long it lasts.
pub(crate) struct Location<C: 'static, S: 'static> {
    pub memory: &'static Memory<C, S>,
    pub path: PathBuf,
    /// 0 turns the cache off
    pub max_age_secs: u64,
}

/// How to ask PID 1 when it last loaded its units.
pub(crate) struct Systemd<'a> {
    /// Set if this cycle uses varlink for it
    pub describe: Option<crate::varlink_system::SharedDescribe>,
    pub dbus: &'a crate::DbusCell,
    pub dbus_timeout: u64,
}

/// One cycle's view of a cache.
pub(crate) struct ReloadCache<C: 'static, S: 'static> {
    location: Location<C, S>,
    /// None if the cache is off
    key: Option<Key<C>>,
    opened_at_secs: u64,
}

impl<C, S> Entry<C, S>
where
    C: PartialEq,
{
    /// A collection time in the future means the clock was set back, so the age
    /// is unknown and the entry is not used.
    fn is_current(&self, key: &Key<C>, now_secs: u64, max_age_secs: u64) -> bool {
        self.key == *key
            && now_secs
                .checked_sub(self.collected_at_secs)
                .is_some_and(|age| age < max_age_secs)
    }
}

impl<C, S> ReloadCache<C, S>
where
    C: Serialize + DeserializeOwned + Clone + PartialEq,
    S: Serialize + DeserializeOwned + Clone,
{
    /// Open before collecting: a reload in between then leaves a key older than
    /// its result, which costs a second collection but never serves a stale one.
    pub async fn open(location: Location<C, S>, config: C, systemd: Systemd<'_>) -> Self {
        let mut key = None;
        if location.max_age_secs > 0 {
            key = Some(Key {
                boot_id: crate::boot::get_boot_id()
                    .await
                    .map_err(|err| debug!("No boot id for {}: {err}", location.path.display()))
                    .ok(),
                units_load: units_load(systemd).await,
                config,
            });
        }
        Self {
            location,
            key,
            opened_at_secs: now_secs(),
        }
    }

    /// Records `cache_hit` on the current span, unless the cache is off. Only
    /// the `collector` span has that field; on any other this does nothing.
    pub async fn get(&self) -> Option<S> {
        let key = self.key.as_ref()?;
        let stats = self.lookup(key).await;
        tracing::Span::current().record("cache_hit", stats.is_some());
        stats
    }

    async fn lookup(&self, key: &Key<C>) -> Option<S> {
        let is_current =
            |entry: &Entry<C, S>| entry.is_current(key, now_secs(), self.location.max_age_secs);
        let in_memory = self.lock().clone().filter(is_current);
        if let Some(entry) = in_memory {
            return Some(entry.stats);
        }
        // Without a boot id a file from a previous boot can't be told apart
        key.boot_id.as_ref()?;
        let entry = read(&self.location.path).await.filter(is_current)?;
        let stats = entry.stats.clone();
        *self.lock() = Some(entry);
        Some(stats)
    }

    pub async fn put(self, stats: S) {
        let Some(key) = self.key.clone() else {
            return;
        };
        let entry = Entry {
            key,
            collected_at_secs: self.opened_at_secs,
            stats,
        };
        if entry.key.boot_id.is_some() {
            write(&self.location.path, &entry).await;
        }
        *self.lock() = Some(entry);
    }

    fn lock(&self) -> std::sync::MutexGuard<'static, Option<Entry<C, S>>> {
        self.location
            .memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

async fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let content = tokio::fs::read(path)
        .await
        .map_err(|err| debug!("No cache read from {}: {err}", path.display()))
        .ok()?;
    serde_json::from_slice(&content)
        .map_err(|err| debug!("Ignoring cache {}: {err}", path.display()))
        .ok()
}

/// Failing to write only costs the next process a collection, so it is logged
/// and never fails the collector.
async fn write<T: Serialize>(path: &Path, entry: &T) {
    let result = async {
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(path, serde_json::to_vec(entry)?).await
    }
    .await;
    if let Err(err) = result {
        debug!("Unable to write cache {}: {err}", path.display());
    }
}

/// When PID 1 last loaded its units, over varlink if this cycle uses it.
///
/// Only a cache key: without it the cache still expires by age, so failing to
/// get it is not an error.
async fn units_load(systemd: Systemd<'_>) -> UnitsLoad {
    if let Some(describe) = systemd.describe {
        match crate::varlink_system::describe(describe).await {
            Ok(runtime) => return UnitsLoad::from_runtime(&runtime),
            Err(err) => debug!("No UnitsLoadTimestamp over varlink: {err:#}"),
        }
    }
    let over_dbus = async {
        let connection = crate::dbus_connection(systemd.dbus, systemd.dbus_timeout).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::Instrument;

    fn key(boot_id: &str, units_load: UnitsLoad, config: &str) -> Key<String> {
        Key {
            boot_id: Some(boot_id.to_string()),
            units_load,
            config: config.to_string(),
        }
    }

    fn entry(key: Key<String>, collected_at_secs: u64) -> Entry<String, u64> {
        Entry {
            key,
            collected_at_secs,
            stats: 42,
        }
    }

    #[test]
    fn test_is_current() {
        let wanted = key("boot", UnitsLoad::At(1), "a");
        let cached = entry(wanted.clone(), 1000);

        assert!(cached.is_current(&wanted, 1000, 60));
        assert!(cached.is_current(&wanted, 1059, 60));
        assert!(!cached.is_current(&wanted, 1060, 60), "expired");
        assert!(!cached.is_current(&wanted, 999, 60), "clock was set back");
        for changed in [
            key("boot", UnitsLoad::At(2), "a"),
            key("other", UnitsLoad::At(1), "a"),
            key("boot", UnitsLoad::At(1), "b"),
        ] {
            assert!(!cached.is_current(&changed, 1000, 60), "{changed:?}");
        }
    }

    #[tokio::test]
    async fn test_get_and_put() {
        // One per process: a second memory cache stands in for a new process
        static FIRST: Memory<String, u64> = Mutex::new(None);
        static SECOND: Memory<String, u64> = Mutex::new(None);
        static BROKEN: Memory<String, u64> = Mutex::new(None);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("monitord").join("cache.json");
        let open = |memory, max_age_secs| ReloadCache {
            location: Location {
                memory,
                path: path.clone(),
                max_age_secs,
            },
            key: (max_age_secs > 0).then(|| key("boot", UnitsLoad::NeverReloaded, "a")),
            opened_at_secs: now_secs(),
        };

        open(&FIRST, 0).put(1).await;
        assert!(!path.exists(), "the cache is off");

        assert_eq!(open(&FIRST, 60).get().await, None);
        open(&FIRST, 60).put(42).await;
        assert_eq!(open(&SECOND, 60).get().await, Some(42), "from disk");
        std::fs::write(&path, b"{\"key\":").expect("write torn file");
        assert_eq!(open(&FIRST, 60).get().await, Some(42), "from memory");
        assert_eq!(open(&SECOND, 60).get().await, Some(42), "now in memory");
        assert_eq!(open(&BROKEN, 60).get().await, None);
        assert_eq!(open(&FIRST, 0).get().await, None, "the cache is off");

        let (spans, _guard) = crate::test_spans::capture();
        for (name, memory, max_age_secs) in [
            ("hit", &FIRST, 60),
            ("miss", &BROKEN, 60),
            ("off", &FIRST, 0),
        ] {
            let span = tracing::debug_span!("collector", name, cache_hit = tracing::field::Empty);
            open(memory, max_age_secs).get().instrument(span).await;
        }
        let cache_hit = |name| {
            let fields = spans.find("collector", "name", name);
            fields.get("cache_hit").cloned()
        };
        assert_eq!(cache_hit("hit").as_deref(), Some("true"));
        assert_eq!(cache_hit("miss").as_deref(), Some("false"));
        assert_eq!(cache_hit("off"), None);
    }
}
