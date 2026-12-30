use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
    },
    time::{Duration, Instant},
};

type Key = (u64, usize, bool);

struct Handles {
    capacity: usize,
    clock: u64,
    entries: HashMap<Key, (u64, File)>,
    oldest: BTreeMap<u64, Key>,
}

pub(crate) struct FileHandleCache {
    handles: Mutex<Handles>,
    next_owner: AtomicU64,
}

pub(crate) struct TorrentAccess {
    cache: Arc<FileHandleCache>,
    owner: u64,
    rename_lock: RwLock<()>,
    policy: Mutex<AccessPolicy>,
}

#[derive(Default)]
struct AccessPolicy {
    paused: bool,
    read_only: bool,
    seeded: Duration,
    seeding_since: Option<Instant>,
}

impl FileHandleCache {
    pub(crate) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            handles: Mutex::new(Handles {
                capacity: capacity.max(1),
                clock: 0,
                entries: HashMap::new(),
                oldest: BTreeMap::new(),
            }),
            next_owner: AtomicU64::default(),
        })
    }

    pub(crate) fn for_torrent(self: &Arc<Self>, paused: bool) -> Arc<TorrentAccess> {
        Arc::new(TorrentAccess {
            cache: self.clone(),
            owner: self.next_owner.fetch_add(1, Ordering::Relaxed),
            rename_lock: RwLock::new(()),
            policy: Mutex::new(AccessPolicy {
                paused,
                ..Default::default()
            }),
        })
    }

    pub(crate) fn len(&self) -> usize {
        self.handles.lock().unwrap().entries.len()
    }
}

impl Handles {
    fn make_room(&mut self) {
        if self.entries.len() == self.capacity {
            let (_, oldest) = self.oldest.pop_first().expect("cache is full");
            self.entries.remove(&oldest);
        }
    }

    fn evict(&mut self, owner: u64) {
        self.entries.retain(|key, (age, _)| {
            if key.0 != owner {
                return true;
            }
            self.oldest.remove(age);
            false
        });
    }
}

impl TorrentAccess {
    pub(crate) fn set_paused(&self, paused: bool) {
        let mut policy = self.policy.lock().unwrap();
        policy.paused = paused;
        policy.update_seeding_clock();
        if paused {
            self.cache.handles.lock().unwrap().evict(self.owner);
        }
    }

    pub(crate) fn set_read_only(&self, read_only: bool) {
        let mut policy = self.policy.lock().unwrap();
        if policy.read_only != read_only {
            policy.read_only = read_only;
            policy.update_seeding_clock();
            self.cache.handles.lock().unwrap().evict(self.owner);
        }
    }

    pub(crate) fn begin_rename(&self) -> RwLockWriteGuard<'_, ()> {
        let guard = self.rename_lock.write().unwrap();
        self.cache.handles.lock().unwrap().evict(self.owner);
        guard
    }

    pub(super) fn read_io_guard(&self) -> RwLockReadGuard<'_, ()> {
        self.rename_lock.read().unwrap()
    }

    pub(crate) fn seeding_time(&self) -> Duration {
        let policy = self.policy.lock().unwrap();
        policy.seeded.saturating_add(
            policy
                .seeding_since
                .map_or(Duration::ZERO, |start| start.elapsed()),
        )
    }

    pub(super) fn with_file<T>(
        &self,
        index: usize,
        writable: bool,
        transient: bool,
        payload_write: bool,
        open: impl FnOnce() -> anyhow::Result<File>,
        operation: impl FnOnce(&File) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        let io_guard = self.read_io_guard();
        self.with_file_under_guard(
            &io_guard,
            index,
            writable,
            transient,
            payload_write,
            open,
            operation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn with_file_under_guard<T>(
        &self,
        _io_guard: &RwLockReadGuard<'_, ()>,
        index: usize,
        writable: bool,
        transient: bool,
        payload_write: bool,
        open: impl FnOnce() -> anyhow::Result<File>,
        operation: impl FnOnce(&File) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        // Keep the lease inside the lock, including transient handles, so concurrent
        // opens cannot raise the number of descriptors above the configured cap.
        let policy = self.policy.lock().unwrap();
        if policy.read_only && payload_write {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "torrent is seeding read-only",
            )
            .into());
        }
        let mut handles = self.cache.handles.lock().unwrap();
        if transient || policy.paused {
            handles.make_room();
            return operation(&open()?);
        }
        let key = (self.owner, index, writable);
        let (old_age, file) = match handles.entries.remove(&key) {
            Some((age, file)) => (Some(age), file),
            None => {
                handles.make_room();
                (None, open()?)
            }
        };
        if let Some(age) = old_age {
            handles.oldest.remove(&age);
        }
        let result = operation(&file);
        handles.clock += 1;
        let age = handles.clock;
        handles.oldest.insert(age, key);
        handles.entries.insert(key, (age, file));
        result
    }
}

impl AccessPolicy {
    fn update_seeding_clock(&mut self) {
        if !self.paused && self.read_only {
            self.seeding_since.get_or_insert_with(Instant::now);
        } else if let Some(start) = self.seeding_since.take() {
            self.seeded = self.seeded.saturating_add(start.elapsed());
        }
    }
}

impl Drop for TorrentAccess {
    fn drop(&mut self) {
        self.cache.handles.lock().unwrap().evict(self.owner);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_lru_tracks_recency_and_pause_evicts_only_one_owner() {
        let cache = FileHandleCache::new(2);
        let a = cache.for_torrent(false);
        let b = cache.for_torrent(false);
        let dir = tempfile::tempdir().unwrap();
        let open = |owner: &TorrentAccess, index| {
            owner
                .with_file(
                    index,
                    false,
                    false,
                    false,
                    || Ok(File::create(dir.path().join("handle"))?),
                    |_| Ok(()),
                )
                .unwrap();
        };
        open(&a, 0);
        open(&b, 0);
        open(&a, 0);
        open(&b, 1);
        let handles = cache.handles.lock().unwrap();
        assert_eq!(handles.entries.len(), 2);
        assert!(handles.entries.contains_key(&(a.owner, 0, false)));
        assert!(!handles.entries.contains_key(&(b.owner, 0, false)));
        drop(handles);
        a.set_paused(true);
        open(&a, 1);
        assert_eq!(cache.len(), 1);
        b.set_read_only(true);
        assert_eq!(cache.len(), 0);
    }
}
