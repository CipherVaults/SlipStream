use crate::{
    exclude::ExcludedFilePatterns,
    ownership::FileIdentity,
    parse_torrent_bytes,
    storage::{
        is_link, open_regular_file, payload_identity, reject_existing_links, validate_local_path,
        validate_save_directory,
    },
    TorrentAddOptions, TorrentError, TorrentManager, MAX_TORRENT_BYTES,
};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    fs, io,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime},
};
use tokio::{
    sync::{broadcast, mpsc, Mutex as AsyncMutex},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;

/// Action applied to a watched `.torrent` file after it is successfully added.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchPostAddAction {
    /// Keep the `.torrent` file in place (tracked so it is not re-added).
    #[default]
    Keep,
    /// Rename `<name>.torrent` to `<name>.torrent.added`.
    RenameAdded,
    /// Remove or recycle the `.torrent` file using the injected deleter callback.
    Recycle,
}

/// Per-watch-folder configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WatchFolderConfig {
    pub watch_dir: PathBuf,
    pub save_dir: Option<PathBuf>,
    pub queue_name: Option<String>,
    pub post_add_action: WatchPostAddAction,
    pub excluded_patterns: ExcludedFilePatterns,
    pub start_paused: bool,
    pub enabled: bool,
}

impl Default for WatchFolderConfig {
    fn default() -> Self {
        Self {
            watch_dir: PathBuf::new(),
            save_dir: None,
            queue_name: None,
            post_add_action: WatchPostAddAction::Keep,
            excluded_patterns: ExcludedFilePatterns::default(),
            start_paused: false,
            enabled: true,
        }
    }
}

/// Injectable callback used by [`WatchPostAddAction::Recycle`] (e.g. OS Recycle Bin).
pub type WatchFileDeleter = Arc<dyn Fn(&Path) -> io::Result<()> + Send + Sync>;

/// Tuning and hook options for [`WatchFolderService`].
#[derive(Clone)]
pub struct WatchFolderServiceOptions {
    /// Delay between file-copy stability probes.
    pub stability_poll_interval: Duration,
    /// Maximum bounded retry count while waiting for a newly dropped file to finish copying.
    pub max_stability_attempts: usize,
    /// Periodic fallback rescan interval (supplements event-driven OS notifications).
    pub safety_rescan_interval: Duration,
    /// Optional injectable deleter callback for [`WatchPostAddAction::Recycle`].
    pub deleter: Option<WatchFileDeleter>,
}

impl std::fmt::Debug for WatchFolderServiceOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchFolderServiceOptions")
            .field("stability_poll_interval", &self.stability_poll_interval)
            .field("max_stability_attempts", &self.max_stability_attempts)
            .field("safety_rescan_interval", &self.safety_rescan_interval)
            .field("has_deleter", &self.deleter.is_some())
            .finish()
    }
}

impl Default for WatchFolderServiceOptions {
    fn default() -> Self {
        Self {
            stability_poll_interval: Duration::from_millis(150),
            max_stability_attempts: 20,
            safety_rescan_interval: Duration::from_secs(15),
            deleter: None,
        }
    }
}

impl WatchFolderServiceOptions {
    pub fn with_deleter<F>(mut self, deleter: F) -> Self
    where
        F: Fn(&Path) -> io::Result<()> + Send + Sync + 'static,
    {
        self.deleter = Some(Arc::new(deleter));
        self
    }
}

/// Details of a torrent successfully added by [`WatchFolderService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WatchFolderAddedEvent {
    pub watch_dir: PathBuf,
    pub torrent_path: PathBuf,
    pub torrent_id: String,
    pub queue_name: Option<String>,
    pub save_dir: Option<PathBuf>,
    pub post_add_action: WatchPostAddAction,
    pub post_add_target: Option<PathBuf>,
}

/// Lifecycle events emitted by [`WatchFolderService`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchFolderEvent {
    Added(WatchFolderAddedEvent),
    SkippedDuplicate {
        watch_dir: PathBuf,
        torrent_path: PathBuf,
        torrent_id: String,
    },
    Failed {
        watch_dir: PathBuf,
        torrent_path: PathBuf,
        error: String,
    },
}

/// Verified, copy-complete `.torrent` payload captured from a watch folder.
#[derive(Debug, Clone)]
pub struct ReadyTorrentFile {
    pub path: PathBuf,
    pub bytes: Bytes,
    pub size: u64,
    pub modified: SystemTime,
    pub(crate) identity: FileIdentity,
}

#[derive(Debug)]
enum WatchSignal {
    Candidate(PathBuf),
    Rescan,
}

struct FolderWorker {
    key: String,
    config: Arc<RwLock<WatchFolderConfig>>,
    cancel: CancellationToken,
    rescan_tx: mpsc::UnboundedSender<WatchSignal>,
    task: JoinHandle<()>,
}

/// Headless, event-driven watch-folder service backed by Windows
/// `ReadDirectoryChangesW` with a periodic safety-rescan fallback.
///
/// Runs entirely on Tokio + background OS threads and therefore continues
/// operating when the desktop window is minimized or in the system tray.
pub struct WatchFolderService {
    manager: Arc<TorrentManager>,
    options: WatchFolderServiceOptions,
    events_tx: broadcast::Sender<WatchFolderEvent>,
    workers: Mutex<Vec<FolderWorker>>,
    update_lock: AsyncMutex<()>,
}

impl WatchFolderService {
    /// Starts watching the configured folders immediately.
    pub fn start(
        manager: Arc<TorrentManager>,
        folders: Vec<WatchFolderConfig>,
        options: WatchFolderServiceOptions,
    ) -> Result<Self, TorrentError> {
        let (service, _) = Self::start_with_events(manager, folders, options)?;
        Ok(service)
    }

    /// Starts watching the configured folders and returns a pre-subscribed
    /// broadcast receiver so callers never miss initial-scan events.
    pub fn start_with_events(
        manager: Arc<TorrentManager>,
        folders: Vec<WatchFolderConfig>,
        options: WatchFolderServiceOptions,
    ) -> Result<(Self, broadcast::Receiver<WatchFolderEvent>), TorrentError> {
        let (events_tx, events_rx) = broadcast::channel(256);
        let service = Self {
            manager,
            options,
            events_tx,
            workers: Mutex::new(Vec::new()),
            update_lock: AsyncMutex::new(()),
        };
        service.replace_workers(folders);
        Ok((service, events_rx))
    }

    /// Subscribes to subsequent watch-folder events.
    pub fn subscribe(&self) -> broadcast::Receiver<WatchFolderEvent> {
        self.events_tx.subscribe()
    }

    /// Triggers an immediate safety rescan on all active watched folders.
    pub fn trigger_rescan(&self) {
        let workers = self.workers.lock().unwrap();
        for worker in workers.iter() {
            let _ = worker.rescan_tx.send(WatchSignal::Rescan);
        }
    }

    /// Diffs the active watch-folder configuration, preserving running workers
    /// (and their processed-file tracking) for still-configured folders, updating
    /// per-folder settings in place, starting newly added folders, and cancelling
    /// only removed or disabled workers.
    pub async fn update_folders(
        &self,
        folders: Vec<WatchFolderConfig>,
    ) -> Result<(), TorrentError> {
        let _update = self.update_lock.lock().await;
        let desired = self.validate_folders(folders);
        let removed = {
            let mut guard = self.workers.lock().unwrap();
            let existing = std::mem::take(&mut *guard);
            let mut existing_by_key: HashMap<String, FolderWorker> = existing
                .into_iter()
                .map(|worker| (worker.key.clone(), worker))
                .collect();
            let mut next_workers = Vec::with_capacity(desired.len());
            for (key, cfg) in desired {
                if let Some(worker) = existing_by_key.remove(&key) {
                    let changed = {
                        let mut current = worker.config.write().unwrap();
                        if *current != cfg {
                            *current = cfg;
                            true
                        } else {
                            false
                        }
                    };
                    if changed {
                        let _ = worker.rescan_tx.send(WatchSignal::Rescan);
                    }
                    next_workers.push(worker);
                } else {
                    next_workers.push(spawn_folder_worker(
                        self.manager.clone(),
                        key,
                        cfg,
                        self.options.clone(),
                        self.events_tx.clone(),
                    ));
                }
            }
            let removed: Vec<FolderWorker> = existing_by_key.into_values().collect();
            for worker in &removed {
                worker.cancel.cancel();
            }
            *guard = next_workers;
            removed
        };
        for worker in removed {
            let _ = worker.task.await;
        }
        Ok(())
    }

    /// Cancels all watch-folder tasks and Windows directory listeners cleanly.
    pub async fn shutdown(self) {
        let workers = {
            let mut guard = self.workers.lock().unwrap();
            for worker in guard.iter() {
                worker.cancel.cancel();
            }
            std::mem::take(&mut *guard)
        };
        for worker in workers {
            let _ = worker.task.await;
        }
    }

    fn validate_folders(
        &self,
        folders: Vec<WatchFolderConfig>,
    ) -> Vec<(String, WatchFolderConfig)> {
        let mut validated = Vec::new();
        let mut seen_dirs = HashSet::new();
        for mut cfg in folders {
            if !cfg.enabled || cfg.watch_dir.as_os_str().is_empty() {
                continue;
            }
            let abs_dir = match validate_watch_dir(&cfg.watch_dir) {
                Ok(abs_dir) => abs_dir,
                Err(error) => {
                    tracing::warn!(
                        dir = %cfg.watch_dir.display(),
                        %error,
                        "skipping invalid or unavailable watch folder"
                    );
                    let _ = self.events_tx.send(WatchFolderEvent::Failed {
                        watch_dir: cfg.watch_dir.clone(),
                        torrent_path: cfg.watch_dir.clone(),
                        error: error.to_string(),
                    });
                    continue;
                }
            };
            let key = normalize_dir_key(&abs_dir);
            if !seen_dirs.insert(key.clone()) {
                continue;
            }
            cfg.watch_dir = abs_dir;
            validated.push((key, cfg));
        }
        validated
    }

    fn replace_workers(&self, folders: Vec<WatchFolderConfig>) {
        let validated = self.validate_folders(folders);
        let mut new_workers = Vec::with_capacity(validated.len());
        for (key, cfg) in validated {
            new_workers.push(spawn_folder_worker(
                self.manager.clone(),
                key,
                cfg,
                self.options.clone(),
                self.events_tx.clone(),
            ));
        }
        *self.workers.lock().unwrap() = new_workers;
    }
}

impl Drop for WatchFolderService {
    fn drop(&mut self) {
        if let Ok(workers) = self.workers.lock() {
            for worker in workers.iter() {
                worker.cancel.cancel();
            }
        }
    }
}

fn validate_watch_dir(dir: &Path) -> Result<PathBuf, TorrentError> {
    validate_local_path(dir)?;
    let abs_dir = std::path::absolute(dir)?;
    validate_save_directory(&abs_dir)?;
    Ok(abs_dir)
}

fn normalize_dir_key(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(windows)]
    {
        let normalized = raw.replace('/', "\\");
        let trimmed = if normalized.len() > 3 {
            normalized.trim_end_matches('\\')
        } else {
            normalized.as_str()
        };
        trimmed.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        let trimmed = if raw.len() > 1 {
            raw.trim_end_matches('/')
        } else {
            raw.as_ref()
        };
        trimmed.to_owned()
    }
}

fn spawn_folder_worker(
    manager: Arc<TorrentManager>,
    key: String,
    initial_config: WatchFolderConfig,
    options: WatchFolderServiceOptions,
    events_tx: broadcast::Sender<WatchFolderEvent>,
) -> FolderWorker {
    let cancel = CancellationToken::new();
    let (signal_tx, mut signal_rx) = mpsc::unbounded_channel();
    let rescan_tx = signal_tx.clone();
    let worker_cancel = cancel.clone();
    let watch_dir = initial_config.watch_dir.clone();
    let shared_config = Arc::new(RwLock::new(initial_config));
    let task_config = Arc::clone(&shared_config);

    let task = tokio::spawn(async move {
        let os_listener =
            spawn_os_directory_listener(watch_dir, signal_tx.clone(), worker_cancel.clone());

        let mut processed: HashMap<PathBuf, (u64, SystemTime)> = HashMap::new();
        let mut rescan_interval = time::interval(
            options
                .safety_rescan_interval
                .max(Duration::from_millis(50)),
        );
        rescan_interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

        // Initial scan picks up `.torrent` files already present before startup.
        let cfg = task_config.read().unwrap().clone();
        scan_directory_once(
            &manager,
            &cfg,
            &options,
            &events_tx,
            &mut processed,
            &worker_cancel,
        )
        .await;

        loop {
            tokio::select! {
                biased;
                () = worker_cancel.cancelled() => break,
                signal = signal_rx.recv() => {
                    match signal {
                        Some(WatchSignal::Candidate(path)) => {
                            if is_torrent_file_path(&path) {
                                let cfg = task_config.read().unwrap().clone();
                                process_candidate(
                                    &manager,
                                    &cfg,
                                    &options,
                                    &events_tx,
                                    &mut processed,
                                    &path,
                                    &worker_cancel,
                                )
                                .await;
                            }
                        }
                        Some(WatchSignal::Rescan) => {
                            let cfg = task_config.read().unwrap().clone();
                            scan_directory_once(
                                &manager,
                                &cfg,
                                &options,
                                &events_tx,
                                &mut processed,
                                &worker_cancel,
                            )
                            .await;
                        }
                        None => break,
                    }
                }
                _ = rescan_interval.tick() => {
                    let cfg = task_config.read().unwrap().clone();
                    scan_directory_once(
                        &manager,
                        &cfg,
                        &options,
                        &events_tx,
                        &mut processed,
                        &worker_cancel,
                    )
                    .await;
                }
            }
        }

        if let Some(listener) = os_listener {
            listener.stop_and_join().await;
        }
    });

    FolderWorker {
        key,
        config: shared_config,
        cancel,
        rescan_tx,
        task,
    }
}

async fn scan_directory_once(
    manager: &Arc<TorrentManager>,
    config: &WatchFolderConfig,
    options: &WatchFolderServiceOptions,
    events_tx: &broadcast::Sender<WatchFolderEvent>,
    processed: &mut HashMap<PathBuf, (u64, SystemTime)>,
    cancel: &CancellationToken,
) {
    let watch_dir = config.watch_dir.clone();
    let entries = tokio::task::spawn_blocking(move || {
        if validate_save_directory(&watch_dir).is_err() {
            return Vec::new();
        }
        let Ok(read_dir) = fs::read_dir(&watch_dir) else {
            return Vec::new();
        };
        let mut paths = Vec::new();
        for entry in read_dir.flatten() {
            let path = entry.path();
            if is_torrent_file_path(&path) {
                paths.push(path);
            }
        }
        paths.sort();
        paths
    })
    .await
    .unwrap_or_default();

    let present: HashSet<PathBuf> = entries.iter().cloned().collect();
    processed.retain(|path, _| present.contains(path));

    for path in entries {
        if cancel.is_cancelled() {
            return;
        }
        process_candidate(
            manager, config, options, events_tx, processed, &path, cancel,
        )
        .await;
    }
}

async fn process_candidate(
    manager: &Arc<TorrentManager>,
    config: &WatchFolderConfig,
    options: &WatchFolderServiceOptions,
    events_tx: &broadcast::Sender<WatchFolderEvent>,
    processed: &mut HashMap<PathBuf, (u64, SystemTime)>,
    path: &Path,
    cancel: &CancellationToken,
) {
    if let Some(&(prev_size, prev_modified)) = processed.get(path) {
        if let Ok(meta) = fs::symlink_metadata(path) {
            if (meta.is_file() || is_link(&meta))
                && meta.len() == prev_size
                && meta.modified().ok() == Some(prev_modified)
            {
                return;
            }
        }
    }

    let ready = match wait_for_torrent_file_ready_classified(
        path,
        options.stability_poll_interval,
        options.max_stability_attempts,
        cancel,
    )
    .await
    {
        Ok(Some(ready)) => ready,
        Ok(None) => return, // File disappeared or cancelled before read.
        Err(WatchProbeError::Fatal(error)) => {
            if let Ok(meta) = fs::symlink_metadata(path) {
                if let Ok(modified) = meta.modified() {
                    processed.insert(path.to_path_buf(), (meta.len(), modified));
                }
            }
            let _ = events_tx.send(WatchFolderEvent::Failed {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                error: error.to_string(),
            });
            return;
        }
        Err(WatchProbeError::Unstable(error)) => {
            let _ = events_tx.send(WatchFolderEvent::Failed {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                error: error.to_string(),
            });
            return;
        }
    };

    if processed.get(path) == Some(&(ready.size, ready.modified)) {
        return;
    }

    let parsed = match parse_torrent_bytes(&ready.bytes, Path::new("")) {
        Ok(meta) => meta,
        Err(error) => {
            processed.insert(path.to_path_buf(), (ready.size, ready.modified));
            let _ = events_tx.send(WatchFolderEvent::Failed {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                error: error.to_string(),
            });
            return;
        }
    };
    let expected_id = parsed.info_hash_v1.map(hex::encode).unwrap_or_default();

    let add_options = TorrentAddOptions {
        save_dir: config.save_dir.clone(),
        start_paused: config.start_paused,
        excluded_file_patterns: config.excluded_patterns.clone(),
        ..Default::default()
    };

    match manager
        .add_pre_resolved_torrent(
            path.to_string_lossy().into_owned(),
            ready.bytes.clone(),
            add_options,
        )
        .await
    {
        Ok(torrent_id) => {
            let post_add_result = {
                let ready = ready.clone();
                let action = config.post_add_action;
                let deleter = options.deleter.clone();
                tokio::task::spawn_blocking(move || {
                    apply_post_add_action(&ready, action, deleter.as_ref())
                })
                .await
                .map_err(|error| {
                    TorrentError::Session(format!("watch folder post-add task failed: {error}"))
                })
                .and_then(|res| res)
            };
            let post_add_target = match post_add_result {
                Ok(target) => {
                    if config.post_add_action == WatchPostAddAction::Keep {
                        processed.insert(path.to_path_buf(), (ready.size, ready.modified));
                    } else {
                        processed.remove(path);
                    }
                    target
                }
                Err(error) => {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "watch folder post-add action failed"
                    );
                    processed.insert(path.to_path_buf(), (ready.size, ready.modified));
                    None
                }
            };
            let _ = events_tx.send(WatchFolderEvent::Added(WatchFolderAddedEvent {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                torrent_id,
                queue_name: config.queue_name.clone(),
                save_dir: config.save_dir.clone(),
                post_add_action: config.post_add_action,
                post_add_target,
            }));
        }
        Err(TorrentError::InvalidState(msg)) if msg.contains("already registered") => {
            processed.insert(path.to_path_buf(), (ready.size, ready.modified));
            let _ = events_tx.send(WatchFolderEvent::SkippedDuplicate {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                torrent_id: expected_id,
            });
        }
        Err(error) => {
            processed.insert(path.to_path_buf(), (ready.size, ready.modified));
            let _ = events_tx.send(WatchFolderEvent::Failed {
                watch_dir: config.watch_dir.clone(),
                torrent_path: path.to_path_buf(),
                error: error.to_string(),
            });
        }
    }
}

enum WatchProbeError {
    Fatal(TorrentError),
    Unstable(TorrentError),
}

impl WatchProbeError {
    fn into_error(self) -> TorrentError {
        match self {
            Self::Fatal(error) | Self::Unstable(error) => error,
        }
    }
}

/// Waits with bounded retries until a newly dropped `.torrent` file finishes copying:
/// non-link regular file, readable without sharing violation (no active writer),
/// non-zero size within [`MAX_TORRENT_BYTES`], and stable `(size, modified)` across
/// two consecutive probes.
pub async fn wait_for_torrent_file_ready(
    path: &Path,
    poll_interval: Duration,
    max_attempts: usize,
    cancel: &CancellationToken,
) -> Result<Option<ReadyTorrentFile>, TorrentError> {
    wait_for_torrent_file_ready_classified(path, poll_interval, max_attempts, cancel)
        .await
        .map_err(WatchProbeError::into_error)
}

async fn wait_for_torrent_file_ready_classified(
    path: &Path,
    poll_interval: Duration,
    max_attempts: usize,
    cancel: &CancellationToken,
) -> Result<Option<ReadyTorrentFile>, WatchProbeError> {
    let attempts = max_attempts.max(2);
    let interval = poll_interval.max(Duration::from_millis(5));
    let mut previous: Option<(u64, SystemTime)> = None;

    for attempt in 0..attempts {
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let probe_path = path.to_path_buf();
        let probe = tokio::task::spawn_blocking(move || probe_file_snapshot(&probe_path))
            .await
            .map_err(|e| {
                WatchProbeError::Unstable(TorrentError::Session(format!(
                    "watch file probe failed: {e}"
                )))
            })?;

        match probe {
            ProbeOutcome::Disappeared => return Ok(None),
            ProbeOutcome::Busy | ProbeOutcome::Empty => {
                previous = None;
            }
            ProbeOutcome::Fatal(error) => return Err(WatchProbeError::Fatal(error)),
            ProbeOutcome::Snapshot {
                size,
                modified,
                identity,
            } => {
                if previous == Some((size, modified)) {
                    let read_path = path.to_path_buf();
                    let read_result = tokio::task::spawn_blocking(move || {
                        read_verified_file(&read_path, size, modified, identity)
                    })
                    .await
                    .map_err(|e| {
                        WatchProbeError::Unstable(TorrentError::Session(format!(
                            "watch file read failed: {e}"
                        )))
                    })?;

                    match read_result {
                        ReadOutcome::Ready(ready) => return Ok(Some(ready)),
                        ReadOutcome::Disappeared => return Ok(None),
                        ReadOutcome::ChangedOrBusy => {
                            previous = None;
                        }
                        ReadOutcome::Fatal(error) => return Err(WatchProbeError::Fatal(error)),
                    }
                } else {
                    previous = Some((size, modified));
                }
            }
        }

        if attempt + 1 < attempts {
            tokio::select! {
                biased;
                () = cancel.cancelled() => return Ok(None),
                () = time::sleep(interval) => {}
            }
        }
    }

    Err(WatchProbeError::Unstable(TorrentError::InvalidState(
        format!(
            "watch folder file did not stabilize within {attempts} probes: {}",
            path.display()
        ),
    )))
}

enum ProbeOutcome {
    Disappeared,
    Busy,
    Empty,
    Fatal(TorrentError),
    Snapshot {
        size: u64,
        modified: SystemTime,
        identity: FileIdentity,
    },
}

enum ReadOutcome {
    Ready(ReadyTorrentFile),
    Disappeared,
    ChangedOrBusy,
    Fatal(TorrentError),
}

fn open_watch_file_no_writer(path: &Path) -> Result<fs::File, io::Error> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        // Omitting FILE_SHARE_WRITE causes Windows to return ERROR_SHARING_VIOLATION (32)
        // whenever another process still holds the file open for writing.
        opts.share_mode(FILE_SHARE_READ);
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts.open(path)
}

fn is_sharing_or_lock_violation(error: &io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(error.raw_os_error(), Some(32 | 33))
    }
    #[cfg(not(windows))]
    {
        error.kind() == io::ErrorKind::WouldBlock
    }
}

fn probe_file_snapshot(path: &Path) -> ProbeOutcome {
    if let Err(error) = reject_existing_links(path) {
        return ProbeOutcome::Fatal(error);
    }
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ProbeOutcome::Disappeared,
        Err(error) if is_sharing_or_lock_violation(&error) => return ProbeOutcome::Busy,
        Err(error) => return ProbeOutcome::Fatal(error.into()),
    };
    if is_link(&meta) || !meta.is_file() {
        return ProbeOutcome::Disappeared;
    }
    let file = match open_watch_file_no_writer(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ProbeOutcome::Disappeared,
        Err(error) if is_sharing_or_lock_violation(&error) => return ProbeOutcome::Busy,
        Err(error) => return ProbeOutcome::Fatal(error.into()),
    };
    let actual_meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return ProbeOutcome::Fatal(error.into()),
    };
    if is_link(&actual_meta) || !actual_meta.is_file() {
        return ProbeOutcome::Disappeared;
    }
    let size = actual_meta.len();
    if size == 0 {
        return ProbeOutcome::Empty;
    }
    if size > MAX_TORRENT_BYTES as u64 {
        return ProbeOutcome::Fatal(TorrentError::Metadata(format!(
            "torrent manifest exceeds maximum size of {MAX_TORRENT_BYTES} bytes"
        )));
    }
    let modified = match actual_meta.modified() {
        Ok(modified) => modified,
        Err(error) => return ProbeOutcome::Fatal(error.into()),
    };
    let identity = match payload_identity(&file) {
        Ok(id) => id,
        Err(error) => return ProbeOutcome::Fatal(error),
    };
    ProbeOutcome::Snapshot {
        size,
        modified,
        identity,
    }
}

fn read_verified_file(
    path: &Path,
    expected_size: u64,
    expected_modified: SystemTime,
    expected_identity: FileIdentity,
) -> ReadOutcome {
    if let Err(error) = reject_existing_links(path) {
        return ReadOutcome::Fatal(error);
    }
    let file = match open_watch_file_no_writer(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return ReadOutcome::Disappeared,
        Err(error) if is_sharing_or_lock_violation(&error) => return ReadOutcome::ChangedOrBusy,
        Err(error) => return ReadOutcome::Fatal(error.into()),
    };
    let meta = match file.metadata() {
        Ok(meta) => meta,
        Err(error) => return ReadOutcome::Fatal(error.into()),
    };
    let Ok(modified) = meta.modified() else {
        return ReadOutcome::ChangedOrBusy;
    };
    let Ok(identity) = payload_identity(&file) else {
        return ReadOutcome::ChangedOrBusy;
    };
    if meta.len() != expected_size || modified != expected_modified || identity != expected_identity
    {
        return ReadOutcome::ChangedOrBusy;
    }

    let mut buf = Vec::with_capacity(usize::try_from(expected_size).unwrap_or(0));
    if let Err(error) = (&file)
        .take(expected_size.saturating_add(1))
        .read_to_end(&mut buf)
    {
        if is_sharing_or_lock_violation(&error) {
            return ReadOutcome::ChangedOrBusy;
        }
        return ReadOutcome::Fatal(error.into());
    }
    if buf.len() as u64 != expected_size {
        return ReadOutcome::ChangedOrBusy;
    }

    ReadOutcome::Ready(ReadyTorrentFile {
        path: path.to_path_buf(),
        bytes: Bytes::from(buf),
        size: expected_size,
        modified: expected_modified,
        identity: expected_identity,
    })
}

fn apply_post_add_action(
    ready: &ReadyTorrentFile,
    action: WatchPostAddAction,
    deleter: Option<&WatchFileDeleter>,
) -> Result<Option<PathBuf>, TorrentError> {
    match action {
        WatchPostAddAction::Keep => Ok(None),
        WatchPostAddAction::RenameAdded => {
            verify_unchanged_before_mutate(ready)?;
            let target = unique_added_path(&ready.path)?;
            fs::rename(&ready.path, &target)?;
            Ok(Some(target))
        }
        WatchPostAddAction::Recycle => {
            verify_unchanged_before_mutate(ready)?;
            if let Some(deleter) = deleter {
                (deleter)(&ready.path)?;
            } else {
                fs::remove_file(&ready.path)?;
            }
            Ok(None)
        }
    }
}

fn verify_unchanged_before_mutate(ready: &ReadyTorrentFile) -> Result<(), TorrentError> {
    let file = open_regular_file(&ready.path)?;
    let meta = file.metadata()?;
    let identity = payload_identity(&file)?;
    if identity != ready.identity || meta.len() != ready.size {
        return Err(TorrentError::InvalidState(
            "watch folder file changed after it was read".into(),
        ));
    }
    Ok(())
}

fn unique_added_path(source: &Path) -> Result<PathBuf, TorrentError> {
    let parent = source
        .parent()
        .ok_or_else(|| TorrentError::InvalidState("watch file has no parent directory".into()))?;
    let file_name = source
        .file_name()
        .ok_or_else(|| TorrentError::InvalidState("watch file has no file name".into()))?;

    let mut base = OsString::from(file_name);
    base.push(".added");
    let primary = parent.join(&base);
    if !primary.exists() {
        return Ok(primary);
    }
    for n in 1u32..1000 {
        let mut candidate = base.clone();
        candidate.push(format!(".{n}"));
        let path = parent.join(candidate);
        if !path.exists() {
            return Ok(path);
        }
    }
    Err(TorrentError::InvalidState(
        "could not allocate unique .added filename".into(),
    ))
}

fn is_torrent_file_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
}

/// Parses a raw Windows `FILE_NOTIFY_INFORMATION` buffer into `(action, filename)` pairs.
/// Pure safe Rust with strict bounds checks.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn parse_notify_information_buffer(buf: &[u8]) -> Vec<(u32, String)> {
    const HEADER_SIZE: usize = 12;
    let mut results = Vec::new();
    let mut offset = 0usize;

    while offset.saturating_add(HEADER_SIZE) <= buf.len() {
        let next_entry_offset =
            u32::from_ne_bytes(buf[offset..offset + 4].try_into().expect("4-byte slice")) as usize;
        let action = u32::from_ne_bytes(
            buf[offset + 4..offset + 8]
                .try_into()
                .expect("4-byte slice"),
        );
        let name_len_bytes = u32::from_ne_bytes(
            buf[offset + 8..offset + 12]
                .try_into()
                .expect("4-byte slice"),
        ) as usize;

        let name_start = offset + HEADER_SIZE;
        let Some(name_end) = name_start.checked_add(name_len_bytes) else {
            break;
        };
        if name_end > buf.len() || !name_len_bytes.is_multiple_of(2) {
            break;
        }
        let utf16: Vec<u16> = buf[name_start..name_end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_ne_bytes(pair))
            .collect();
        let name = String::from_utf16_lossy(&utf16);
        results.push((action, name));

        if next_entry_offset == 0 {
            break;
        }
        let Some(next) = offset.checked_add(next_entry_offset) else {
            break;
        };
        if next <= offset || next > buf.len() {
            break;
        }
        offset = next;
    }

    results
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
enum OverlappedErrorAction {
    Stop,
    RescanAndContinue,
    RescanAndStop,
}

#[cfg_attr(not(windows), allow(dead_code))]
fn classify_overlapped_error(win32_error: u32) -> OverlappedErrorAction {
    const WIN32_ERROR_FILE_NOT_FOUND: u32 = 2;
    const WIN32_ERROR_PATH_NOT_FOUND: u32 = 3;
    const WIN32_ERROR_ACCESS_DENIED: u32 = 5;
    const WIN32_ERROR_INVALID_HANDLE: u32 = 6;
    const WIN32_ERROR_NETNAME_DELETED: u32 = 64;
    const WIN32_ERROR_BAD_NET_NAME: u32 = 67;
    const WIN32_ERROR_OPERATION_ABORTED: u32 = 995;

    match win32_error {
        WIN32_ERROR_OPERATION_ABORTED => OverlappedErrorAction::Stop,
        WIN32_ERROR_FILE_NOT_FOUND
        | WIN32_ERROR_PATH_NOT_FOUND
        | WIN32_ERROR_ACCESS_DENIED
        | WIN32_ERROR_INVALID_HANDLE
        | WIN32_ERROR_NETNAME_DELETED
        | WIN32_ERROR_BAD_NET_NAME => OverlappedErrorAction::RescanAndStop,
        // Includes ERROR_NOTIFY_ENUM_DIR (1022) and transient errors: trigger rescan and keep watching.
        _ => OverlappedErrorAction::RescanAndContinue,
    }
}

#[cfg(windows)]
mod platform {
    use super::{
        classify_overlapped_error, is_torrent_file_path, parse_notify_information_buffer,
        OverlappedErrorAction, WatchSignal,
    };
    use std::{os::windows::ffi::OsStrExt, path::PathBuf, ptr, sync::Arc};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, GetLastError, ERROR_IO_PENDING, HANDLE, INVALID_HANDLE_VALUE,
            WAIT_OBJECT_0, WAIT_TIMEOUT,
        },
        Storage::FileSystem::{
            CreateFileW, ReadDirectoryChangesW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED,
            FILE_ACTION_RENAMED_NEW_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
            FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_FILE_NAME,
            FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            Threading::{CreateEventW, ResetEvent, SetEvent, WaitForMultipleObjects},
            IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        },
    };

    const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_LAST_WRITE
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_CREATION;

    struct OwnedHandle(HANDLE);

    // Win32 file/event handles are safe to transfer across threads.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl OwnedHandle {
        fn new(handle: HANDLE) -> Option<Self> {
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                None
            } else {
                Some(Self(handle))
            }
        }

        fn raw(&self) -> HANDLE {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    pub(super) struct OsDirectoryListener {
        stop_event: Arc<OwnedHandle>,
        thread: Option<std::thread::JoinHandle<()>>,
        bridge_task: tokio::task::JoinHandle<()>,
    }

    impl OsDirectoryListener {
        pub(super) async fn stop_and_join(mut self) {
            unsafe {
                SetEvent(self.stop_event.raw());
            }
            self.bridge_task.abort();
            if let Some(thread) = self.thread.take() {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
            }
        }
    }

    impl Drop for OsDirectoryListener {
        fn drop(&mut self) {
            unsafe {
                SetEvent(self.stop_event.raw());
            }
            self.bridge_task.abort();
        }
    }

    pub(super) fn spawn_os_directory_listener(
        watch_dir: PathBuf,
        signal_tx: mpsc::UnboundedSender<WatchSignal>,
        cancel: CancellationToken,
    ) -> Option<OsDirectoryListener> {
        let stop_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let stop_event = Arc::new(OwnedHandle::new(stop_raw)?);
        let bridge_stop = Arc::clone(&stop_event);
        let bridge_cancel = cancel.clone();
        let bridge_task = tokio::spawn(async move {
            bridge_cancel.cancelled().await;
            unsafe {
                SetEvent(bridge_stop.raw());
            }
        });

        let thread_stop = Arc::clone(&stop_event);
        let thread = std::thread::Builder::new()
            .name("slipstream-watch-dir".into())
            .spawn(move || {
                run_read_directory_changes(watch_dir, signal_tx, cancel, thread_stop);
            })
            .ok()?;

        Some(OsDirectoryListener {
            stop_event,
            thread: Some(thread),
            bridge_task,
        })
    }

    fn run_read_directory_changes(
        watch_dir: PathBuf,
        signal_tx: mpsc::UnboundedSender<WatchSignal>,
        cancel: CancellationToken,
        stop_event: Arc<OwnedHandle>,
    ) {
        let wide_path: Vec<u16> = watch_dir
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        let dir_raw = unsafe {
            CreateFileW(
                wide_path.as_ptr(),
                FILE_LIST_DIRECTORY,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        let Some(dir_handle) = OwnedHandle::new(dir_raw) else {
            tracing::warn!(
                dir = %watch_dir.display(),
                error = %std::io::Error::last_os_error(),
                "could not open watch directory for ReadDirectoryChangesW; falling back to safety rescan"
            );
            return;
        };

        let io_raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        let Some(io_event) = OwnedHandle::new(io_raw) else {
            return;
        };

        // 16 KiB u32-aligned buffer for FILE_NOTIFY_INFORMATION records.
        let mut buffer = vec![0u32; 4096];
        let buf_byte_len = (buffer.len() * std::mem::size_of::<u32>()) as u32;

        'outer: while !cancel.is_cancelled() {
            unsafe {
                ResetEvent(io_event.raw());
            }
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = io_event.raw();
            let mut bytes_returned: u32 = 0;

            let started = unsafe {
                ReadDirectoryChangesW(
                    dir_handle.raw(),
                    buffer.as_mut_ptr().cast(),
                    buf_byte_len,
                    0, // non-recursive watch folder
                    NOTIFY_FILTER,
                    &mut bytes_returned,
                    &mut overlapped,
                    None,
                )
            };
            if started == 0 {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    tracing::warn!(
                        dir = %watch_dir.display(),
                        win32_error = err,
                        "ReadDirectoryChangesW failed; relying on safety rescan"
                    );
                    break;
                }
            }

            let wait_handles = [stop_event.raw(), io_event.raw()];
            loop {
                let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, 500) };
                if wait == WAIT_OBJECT_0 || cancel.is_cancelled() {
                    // Cancel pending overlapped I/O and wait for kernel release before
                    // dropping `overlapped` and `buffer`.
                    unsafe {
                        CancelIoEx(dir_handle.raw(), &overlapped);
                        let mut ignored = 0u32;
                        GetOverlappedResult(dir_handle.raw(), &overlapped, &mut ignored, 1);
                    }
                    break 'outer;
                }
                if wait == WAIT_OBJECT_0 + 1 {
                    let mut transferred = 0u32;
                    let ok = unsafe {
                        GetOverlappedResult(dir_handle.raw(), &overlapped, &mut transferred, 0)
                    };
                    if ok == 0 {
                        let err = unsafe { GetLastError() };
                        match classify_overlapped_error(err) {
                            OverlappedErrorAction::Stop => break 'outer,
                            OverlappedErrorAction::RescanAndStop => {
                                let _ = signal_tx.send(WatchSignal::Rescan);
                                break 'outer;
                            }
                            OverlappedErrorAction::RescanAndContinue => {
                                tracing::debug!(
                                    dir = %watch_dir.display(),
                                    win32_error = err,
                                    "ReadDirectoryChangesW overlapped error; rescanning and continuing"
                                );
                                if signal_tx.send(WatchSignal::Rescan).is_err() {
                                    break 'outer;
                                }
                                continue 'outer;
                            }
                        }
                    }
                    if transferred == 0 {
                        // Kernel notification buffer overflowed: trigger full rescan.
                        if signal_tx.send(WatchSignal::Rescan).is_err() {
                            break 'outer;
                        }
                    } else {
                        let byte_len = (transferred as usize).min(buf_byte_len as usize);
                        let raw_bytes = unsafe {
                            std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), byte_len)
                        };
                        for (action, name) in parse_notify_information_buffer(raw_bytes) {
                            if matches!(
                                action,
                                FILE_ACTION_ADDED
                                    | FILE_ACTION_MODIFIED
                                    | FILE_ACTION_RENAMED_NEW_NAME
                            ) {
                                let candidate = watch_dir.join(name);
                                if is_torrent_file_path(&candidate)
                                    && signal_tx.send(WatchSignal::Candidate(candidate)).is_err()
                                {
                                    break 'outer;
                                }
                            }
                        }
                    }
                    break;
                }
                if wait == WAIT_TIMEOUT {
                    continue;
                }
                // WAIT_FAILED or unexpected wait result: cancel overlapped I/O safely.
                unsafe {
                    CancelIoEx(dir_handle.raw(), &overlapped);
                    let mut ignored = 0u32;
                    GetOverlappedResult(dir_handle.raw(), &overlapped, &mut ignored, 1);
                }
                break 'outer;
            }
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::WatchSignal;
    use std::path::PathBuf;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    pub(super) struct OsDirectoryListener;

    impl OsDirectoryListener {
        pub(super) async fn stop_and_join(self) {}
    }

    pub(super) fn spawn_os_directory_listener(
        _watch_dir: PathBuf,
        _signal_tx: mpsc::UnboundedSender<WatchSignal>,
        _cancel: CancellationToken,
    ) -> Option<OsDirectoryListener> {
        None
    }
}

use platform::spawn_os_directory_listener;

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_notify_entry(next_offset: u32, action: u32, name: &str) -> Vec<u8> {
        let utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = (utf16.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(&next_offset.to_ne_bytes());
        out.extend_from_slice(&action.to_ne_bytes());
        out.extend_from_slice(&name_bytes.to_ne_bytes());
        for unit in utf16 {
            out.extend_from_slice(&unit.to_ne_bytes());
        }
        if next_offset as usize > out.len() {
            out.resize(next_offset as usize, 0);
        }
        out
    }

    #[test]
    fn parses_chained_file_notify_information_records_safely() {
        let first_raw = encode_notify_entry(0, 1, "ubuntu-24.04.torrent");
        let aligned_next = ((first_raw.len() + 3) & !3) as u32;
        let mut buf = encode_notify_entry(aligned_next, 1, "ubuntu-24.04.torrent");
        buf.extend(encode_notify_entry(0, 5, "東京-linux.torrent"));

        let parsed = parse_notify_information_buffer(&buf);
        assert_eq!(
            parsed,
            vec![
                (1, "ubuntu-24.04.torrent".to_owned()),
                (5, "東京-linux.torrent".to_owned()),
            ]
        );

        // Truncated or odd-byte-length buffers must never panic.
        assert!(parse_notify_information_buffer(&[0, 1, 2]).is_empty());
        let mut bad = vec![0u8; 16];
        bad[8..12].copy_from_slice(&3u32.to_ne_bytes()); // odd UTF-16 byte count
        assert!(parse_notify_information_buffer(&bad).is_empty());
    }

    #[test]
    fn unique_added_path_appends_added_and_avoids_clobbering() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("release.torrent");
        fs::write(&src, b"test").unwrap();

        let first = unique_added_path(&src).unwrap();
        assert_eq!(first, dir.path().join("release.torrent.added"));

        fs::write(&first, b"existing").unwrap();
        let second = unique_added_path(&src).unwrap();
        assert_eq!(second, dir.path().join("release.torrent.added.1"));
    }

    #[test]
    fn classify_overlapped_error_continues_on_notify_enum_dir_and_stops_on_fatal_errors() {
        assert_eq!(
            classify_overlapped_error(1022), // ERROR_NOTIFY_ENUM_DIR
            OverlappedErrorAction::RescanAndContinue
        );
        assert_eq!(
            classify_overlapped_error(995), // ERROR_OPERATION_ABORTED
            OverlappedErrorAction::Stop
        );
        assert_eq!(
            classify_overlapped_error(6), // ERROR_INVALID_HANDLE
            OverlappedErrorAction::RescanAndStop
        );
        assert_eq!(
            classify_overlapped_error(5), // ERROR_ACCESS_DENIED
            OverlappedErrorAction::RescanAndStop
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_sharing_violation_excludes_generic_permission_denied() {
        assert!(is_sharing_or_lock_violation(&io::Error::from_raw_os_error(
            32
        )));
        assert!(is_sharing_or_lock_violation(&io::Error::from_raw_os_error(
            33
        )));
        assert!(!is_sharing_or_lock_violation(
            &io::Error::from_raw_os_error(5)
        ));
        assert!(!is_sharing_or_lock_violation(&io::Error::new(
            io::ErrorKind::PermissionDenied,
            "access denied"
        )));
    }
}
