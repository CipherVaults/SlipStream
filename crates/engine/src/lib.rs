//! HTTP downloads with resumable ranges, persistent queues, and batched telemetry.

mod browser_replay;
mod browserlike;
mod download;
pub mod folder;
mod hosts;
mod http;
pub mod hub;
mod limiter;
pub mod mirrors;
mod output;
mod proxy;
mod ranges;
pub mod remotezip;
pub mod repair;
mod site_rules;
pub mod sites;
mod storage;
#[cfg(test)]
mod tests;
mod wildcard;

pub use browserlike::HostConnectionMode;
pub use download::{select_speed_weighted_split, SplitCandidate, SplitDecision};
pub use hosts::{parse_retry_after, HostBackoffGate, HostLimits, LearnedHostLimit};
pub use http::{listing_client_with_proxy, validate_redirect_target};
pub use output::{
    available_space_after_reservations, check_disk_space_with_reservations, numbered_filename,
    storage_volume_key, DiskReservation,
};
pub use proxy::{system_http_proxy_for, EngineProxyConfig};
pub use remotezip::{RemoteZipEntry, RemoteZipExtractOptions, RemoteZipPreview};
pub use repair::ResumeMetadata;
pub use site_rules::{site_rule_headers_for_url, EngineSiteRule, SiteRuleMatcher};
pub use sites::is_supported_file_host_url;
pub use slipstream_protocol::{
    AddHttpDownloadRequest, PostQueueAction, RefreshDownloadUrlRequest, SegmentSnapshot,
    SegmentState, SiteProxyMode, SiteRule, TelemetryBatch, TransferSnapshot, TransferStatus,
};
pub use wildcard::{expand_wildcard_url, MAX_WILDCARD_EXPANSION};

use chrono::Utc;
use http::{filename_from_url, sanitize_http_url_credentials, Http, Source};
use limiter::Limiter;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use slipstream_protocol::{
    sanitize_filename, validate_http_url, DuplicateMatch, TransferKind, UI_SEGMENT_COUNT,
};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;
use storage::{Database, Record, Segments};
use tokio::sync::{broadcast, watch, Mutex as AsyncMutex, Notify, OwnedMutexGuard};
use tokio::task::{Id, JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior};
use url::Url;
use uuid::Uuid;

pub(crate) type SiteAuthorization =
    dyn Fn(&Url) -> Option<reqwest::header::HeaderValue> + Send + Sync;

pub const DEFAULT_QUEUE: &str = "default";
const TELEMETRY_PERIOD: Duration = Duration::from_millis(50);

pub type Result<T> = std::result::Result<T, EngineError>;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Site(#[from] sites::SiteRefusal),
    #[error("download form failed: {0}")]
    Form(Box<EngineError>),
    #[error(transparent)]
    Url(#[from] slipstream_protocol::UrlSecurityError),
    #[error(transparent)]
    Path(#[from] slipstream_protocol::PathSecurityError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
    #[error(transparent)]
    Serialization(#[from] serde_json::Error),
    #[error(transparent)]
    Task(#[from] tokio::task::JoinError),
    #[error(transparent)]
    Http(reqwest::Error),
    #[error("HTTP {}", format_http_status(*.status))]
    Status {
        status: reqwest::StatusCode,
        retry_after: Option<Duration>,
        sent_cookie: bool,
        host: String,
    },
    #[error("invalid HTTP response: {0}")]
    InvalidResponse(&'static str),
    #[error("blocked connection to {0}")]
    BlockedAddress(IpAddr),
    #[error("{0}")]
    InvalidRequest(String),
    #[error("transfer or queue '{0}' was not found")]
    NotFound(String),
    #[error("{0}")]
    InvalidState(&'static str),
    #[error("{0} checksum mismatch")]
    ChecksumMismatch(&'static str),
    #[error("insufficient disk space: need {needed_bytes} bytes, but only {available_bytes} bytes available after {reserved_bytes} bytes reserved by active/queued downloads")]
    InsufficientDiskSpace {
        needed_bytes: u64,
        available_bytes: u64,
        reserved_bytes: u64,
    },
    #[error("download stopped")]
    Interrupted,
    #[error("download representation changed or server refused its range")]
    RestartRequired,
    #[error("remote file changed")]
    FileChanged,
    #[error("download engine is closed")]
    Closed,
}

fn format_http_status(status: reqwest::StatusCode) -> String {
    match status.as_u16() {
        460 => "460 Connection Limit Exceeded".to_owned(),
        509 => "509 Bandwidth Limit Exceeded".to_owned(),
        520 => "520 Web Server Returned an Unknown Error".to_owned(),
        521 => "521 Web Server Is Down".to_owned(),
        522 => "522 Connection Timed Out".to_owned(),
        523 => "523 Origin Is Unreachable".to_owned(),
        524 => "524 A Timeout Occurred".to_owned(),
        525 => "525 SSL Handshake Failed".to_owned(),
        526 => "526 Invalid SSL Certificate".to_owned(),
        _ if status.canonical_reason().is_none() => {
            format!("{} Server Rejected Request", status.as_u16())
        }
        _ => status.to_string(),
    }
}

impl EngineError {
    fn is_transient(&self) -> bool {
        match self {
            Self::Http(error) => {
                error.is_connect()
                    || error.is_timeout()
                    || error.is_body()
                    || error.is_decode()
                    || error.is_request()
            }
            Self::Status { status, .. } => {
                status.is_server_error()
                    || matches!(status.as_u16(), 408 | 421 | 425 | 429 | 460..=499)
            }
            Self::Io(error) => error.kind() == std::io::ErrorKind::UnexpectedEof,
            _ => false,
        }
    }

    fn retry_after(&self) -> Duration {
        match self {
            Self::Status { retry_after, .. } => retry_after.unwrap_or_default(),
            _ => Duration::ZERO,
        }
    }
}

#[derive(Debug, Clone)]
pub struct EngineConfig {
    pub db_path: PathBuf,
    pub default_download_dir: PathBuf,
    pub default_connections: u8,
    pub max_concurrent_downloads: usize,
    pub global_speed_limit_bps: Option<u64>,
    /// Allows loopback connections for isolated tests. Other blocked IPs stay blocked.
    pub allow_loopback: bool,
    pub request_timeout: Duration,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            db_path: "slipstream.sqlite".into(),
            default_download_dir: ".".into(),
            default_connections: 16,
            max_concurrent_downloads: 4,
            global_speed_limit_bps: None,
            allow_loopback: false,
            request_timeout: Duration::from_secs(30),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueConfig {
    pub id: String,
    pub max_concurrent_downloads: usize,
    pub post_action: PostQueueAction,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub speed_limit_bps: Option<u64>,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self {
            id: DEFAULT_QUEUE.into(),
            max_concurrent_downloads: 4,
            post_action: PostQueueAction::None,
            paused: false,
            speed_limit_bps: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExtendedHttpOptions {
    /// Allows a browser handoff to keep the same transfer identity across retries.
    pub transfer_id: Option<Uuid>,
    pub expected_md5: Option<String>,
    pub speed_limit_bps: Option<u64>,
    pub start_paused: bool,
    pub overwrite_existing: bool,
    pub description: Option<String>,
}

#[derive(Debug, Clone)]
pub enum EngineEvent {
    StatusChanged {
        transfer_id: String,
        status: TransferStatus,
    },
    SegmentSplit {
        transfer_id: String,
        lower_index: u8,
        upper_index: u8,
        split_point: u64,
    },
    QueueDrained {
        queue_id: String,
        action: PostQueueAction,
    },
}

#[derive(Clone)]
pub struct DownloadEngine {
    inner: Arc<Inner>,
    runtime: Arc<Runtime>,
}

struct Runtime {
    inner: Arc<Inner>,
    supervisor: tokio::sync::Mutex<Option<JoinHandle<Result<()>>>>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.inner.request_shutdown();
    }
}

pub(crate) struct Inner {
    site_authorization: RwLock<Option<Arc<SiteAuthorization>>>,
    config: EngineConfig,
    http: RwLock<Arc<Http>>,
    global_limiter: Limiter,
    events: broadcast::Sender<EngineEvent>,
    telemetry: broadcast::Sender<TelemetryBatch>,
    wake: Notify,
    outputs: Arc<AsyncMutex<()>>,
    state: Mutex<State>,
    mark_downloads: std::sync::atomic::AtomicBool,
    host_limits: Arc<HostLimits>,
}

struct State {
    database: Option<Database>,
    jobs: HashMap<String, Job>,
    queues: HashMap<String, QueueConfig>,
    queue_limiters: HashMap<String, Arc<Limiter>>,
    armed_queues: HashSet<String>,
    incomplete_queues: HashSet<String>,
    running: HashMap<String, RunControl>,
    concurrency: usize,
    scheduling_paused: bool,
    closing: bool,
}

struct RunControl {
    task: Id,
    stop: watch::Sender<bool>,
    done: watch::Sender<Option<std::result::Result<TransferStatus, String>>>,
    desired: Option<TransferStatus>,
    manual_pause: bool,
    queue_pause: bool,
    max_connections: watch::Sender<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PauseReason {
    Manual,
    Queue,
    Automation,
    None,
}

pub(crate) struct Job {
    record: Record,
    segments: Segments,
    limiter: Arc<Limiter>,
    pub connect_rtt_ms: Option<u32>,
    pub connection: Option<slipstream_protocol::ObservedConnection>,
}

impl State {
    fn update_queue_limiter(&mut self, config: &QueueConfig) {
        let limiter = self
            .queue_limiters
            .entry(config.id.clone())
            .or_insert_with(|| Arc::new(Limiter::new(config.speed_limit_bps)));
        if limiter.rate() != config.speed_limit_bps.filter(|&rate| rate > 0) {
            limiter.set(config.speed_limit_bps);
        }
    }

    fn arm_queue(&mut self, queue_id: String) {
        if self.armed_queues.insert(queue_id.clone()) {
            self.incomplete_queues.remove(&queue_id);
        }
    }

    fn disarm_queue(&mut self, queue_id: &str) {
        self.armed_queues.remove(queue_id);
        self.incomplete_queues.remove(queue_id);
    }

    fn mark_queue_incomplete(&mut self, queue_id: String) {
        if self.armed_queues.contains(&queue_id) {
            self.incomplete_queues.insert(queue_id);
        }
    }

    fn open(&self) -> Result<()> {
        if self.closing {
            return Err(EngineError::Closed);
        }
        Ok(())
    }

    fn db(&self) -> Result<&Database> {
        self.database.as_ref().ok_or(EngineError::Closed)
    }

    fn job(&self, id: &str) -> Result<&Job> {
        self.jobs
            .get(id)
            .ok_or_else(|| EngineError::NotFound(id.into()))
    }

    fn job_mut(&mut self, id: &str) -> Result<(&mut Database, &mut Job)> {
        let job = self
            .jobs
            .get_mut(id)
            .ok_or_else(|| EngineError::NotFound(id.into()))?;
        Ok((self.database.as_mut().ok_or(EngineError::Closed)?, job))
    }
}

impl DownloadEngine {
    pub async fn new(config: EngineConfig) -> Result<Self> {
        Self::new_with_proxy(config, EngineProxyConfig::default()).await
    }

    pub async fn new_with_proxy(config: EngineConfig, proxy: EngineProxyConfig) -> Result<Self> {
        Self::new_with_site_rules(config, proxy, Vec::new()).await
    }

    pub async fn new_with_site_rules(
        config: EngineConfig,
        proxy: EngineProxyConfig,
        site_rules: Vec<SiteRule>,
    ) -> Result<Self> {
        let http = Http::configured(
            config.allow_loopback,
            config.request_timeout,
            proxy,
            Arc::new(SiteRuleMatcher::new(site_rules)?),
            Arc::default(),
            Arc::default(),
            Arc::default(),
        )?;
        let path = config.db_path.clone();
        let (database, queues, jobs) = tokio::task::spawn_blocking(move || {
            let mut db = Database::open(&path)?;
            let mut queues = db.queues()?;
            if !queues.contains_key(DEFAULT_QUEUE) {
                let queue = QueueConfig::default();
                db.save_queue(&queue)?;
                queues.insert(queue.id.clone(), queue);
            }
            let mut jobs = HashMap::new();
            let mut recovered = Vec::new();
            for (mut record, mut segments) in db.transfers()? {
                if !queues.contains_key(&record.queue_id) {
                    record.queue_id = DEFAULT_QUEUE.into();
                    record.queue_paused = false;
                    db.save_record(&record)?;
                }
                if matches!(
                    record.status,
                    TransferStatus::Active | TransferStatus::Probing
                ) {
                    if output::recovered_commit(&record)? {
                        recovered.push((record.updated_at, record.id.clone()));
                    } else {
                        record.set_status(TransferStatus::Paused);
                        for segment in segments.values_mut() {
                            segment.settled(SegmentState::Paused);
                        }
                        record.commit_digest = None;
                        db.replace_segments(&record, &segments)?;
                    }
                } else if matches!(
                    record.status,
                    TransferStatus::Completed | TransferStatus::Canceled
                ) {
                    let prev_headers = !record.headers.is_empty();
                    let prev_referrer = record.referrer.is_some();
                    let prev_origin = record.origin_page_url.is_some();
                    let prev_envelope = record.protected_fields.is_some();
                    let prev_url = record.source_url.clone();
                    let prev_mirrors = record.mirror_urls.clone();
                    scrub_record_credentials(&mut record);
                    if prev_headers
                        || prev_referrer
                        || prev_origin
                        || prev_envelope
                        || record.source_url != prev_url
                        || record.mirror_urls != prev_mirrors
                    {
                        db.save_record(&record)?;
                    }
                } else if record.request_fields_unavailable
                    && record.status == TransferStatus::Queued
                {
                    record.set_status(TransferStatus::Paused);
                    db.save_record(&record)?;
                }
                jobs.insert(
                    record.id.clone(),
                    Job {
                        limiter: Arc::new(Limiter::new(record.speed_limit_bps)),
                        segments,
                        record,
                        connect_rtt_ms: None,
                        connection: None,
                    },
                );
            }
            recovered.sort_unstable();
            for (_, id) in recovered {
                save_completed(&mut db, &mut jobs, &id)?;
            }
            Ok::<_, EngineError>((db, queues, jobs))
        })
        .await??;

        let armed_queues = jobs
            .values()
            .filter(|job| is_queued_work(job.record.status))
            .map(|job| job.record.queue_id.clone())
            .collect();
        let queue_limiters = queues
            .iter()
            .map(|(id, queue)| (id.clone(), Arc::new(Limiter::new(queue.speed_limit_bps))))
            .collect();
        let inner = Arc::new(Inner {
            site_authorization: RwLock::default(),
            mark_downloads: std::sync::atomic::AtomicBool::new(true),
            host_limits: Arc::clone(&http.limits),
            http: RwLock::new(Arc::new(http)),
            global_limiter: Limiter::new(config.global_speed_limit_bps),
            events: broadcast::channel(256).0,
            telemetry: broadcast::channel(32).0,
            wake: Notify::new(),
            outputs: Arc::new(AsyncMutex::new(())),
            state: Mutex::new(State {
                database: Some(database),
                jobs,
                queues,
                queue_limiters,
                armed_queues,
                incomplete_queues: HashSet::new(),
                running: HashMap::new(),
                concurrency: config.max_concurrent_downloads.max(1),
                scheduling_paused: false,
                closing: false,
            }),
            config,
        });
        let supervisor = tokio::spawn(Arc::clone(&inner).supervise());
        Ok(Self {
            runtime: Arc::new(Runtime {
                inner: Arc::clone(&inner),
                supervisor: tokio::sync::Mutex::new(Some(supervisor)),
            }),
            inner,
        })
    }

    pub fn set_proxy_config(&self, config: EngineProxyConfig) -> Result<()> {
        let mut current = self.inner.http.write().unwrap();
        let http = Http::configured(
            self.inner.config.allow_loopback,
            self.inner.config.request_timeout,
            config,
            Arc::clone(&current.rules),
            Arc::clone(&current.modes),
            Arc::clone(&current.limits),
            Arc::clone(&current.backoff),
        )?;
        *current = Arc::new(http);
        Ok(())
    }

    pub fn set_site_rules(&self, rules: Vec<SiteRule>) -> Result<()> {
        self.set_site_rules_with_options(rules.into_iter().map(EngineSiteRule::from).collect())
    }

    pub fn set_site_rules_with_options(&self, rules: Vec<EngineSiteRule>) -> Result<()> {
        let rules = Arc::new(SiteRuleMatcher::new_with_options(rules)?);
        let mut current = self.inner.http.write().unwrap();
        *current = Arc::new(Http::configured(
            self.inner.config.allow_loopback,
            self.inner.config.request_timeout,
            current.config.clone(),
            rules,
            Arc::clone(&current.modes),
            Arc::clone(&current.limits),
            Arc::clone(&current.backoff),
        )?);
        Ok(())
    }

    /// Resolve the active site-rule headers for `url` (respecting cross-origin
    /// credential stripping and per-site HTTPS->HTTP opt-in when `initial_url` is set).
    pub fn site_rule_headers_for_url(
        &self,
        url: &str,
        initial_url: Option<&str>,
    ) -> Result<HashMap<String, String>> {
        let target = validate_http_url(url)?;
        let initial = initial_url.map(validate_http_url).transpose()?;
        let http = Arc::clone(&self.inner.http.read().unwrap());
        Ok(http.rules.headers_for_url(&target, initial.as_ref()))
    }

    pub fn host_backoff_gate(&self) -> Arc<HostBackoffGate> {
        Arc::clone(&self.inner.http.read().unwrap().backoff)
    }

    /// Return total bytes currently reserved by active/queued transfers on the
    /// storage volume backing `path`.
    pub fn reserved_bytes_on_volume(&self, path: &Path) -> u64 {
        let target_volume = output::storage_volume_key(path);
        let reservations = self.inner.collect_active_reservations(None);
        let (_, reserved) =
            output::available_space_after_reservations(u64::MAX, &target_volume, &reservations);
        reserved
    }

    pub fn is_manually_paused(&self, id: &str) -> Result<bool> {
        Ok(self.inner.lock().job(id)?.record.manually_paused)
    }

    pub fn learned_host_limits(&self) -> Vec<LearnedHostLimit> {
        self.inner.host_limits.learned()
    }

    pub fn set_mark_downloads(&self, enabled: bool) {
        self.inner
            .mark_downloads
            .store(enabled, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn forget_host_limit(&self, host: &str) {
        self.inner.host_limits.forget(host);
    }

    pub fn host_connection_mode(&self, host: &str) -> HostConnectionMode {
        self.inner.http.read().unwrap().modes.get(host)
    }
    /// Resolve managed authorization when a primary or mirror source is used.
    /// These headers are scoped to the attempt and never written to the database.
    pub fn set_site_authorization_provider(
        &self,
        provider: impl Fn(&Url) -> Option<reqwest::header::HeaderValue> + Send + Sync + 'static,
    ) {
        *self.inner.site_authorization.write().unwrap() = Some(Arc::new(provider));
    }

    pub async fn add_http_download(&self, request: AddHttpDownloadRequest) -> Result<String> {
        self.add_http_download_with_options(request, ExtendedHttpOptions::default())
            .await
    }

    pub async fn add_http_download_with_options(
        &self,
        request: AddHttpDownloadRequest,
        options: ExtendedHttpOptions,
    ) -> Result<String> {
        let mut record = self.new_http_record(request, options)?;
        {
            let state = self.inner.lock();
            state.open()?;
            if !state.queues.contains_key(&record.queue_id) {
                return Err(EngineError::NotFound(record.queue_id));
            }
        }
        tokio::fs::create_dir_all(&record.save_dir).await?;
        record.save_dir = tokio::fs::canonicalize(&record.save_dir).await?;
        record.paths()?;
        if record.status == TransferStatus::Queued {
            if let Some(needed) = record.total.filter(|&bytes| bytes > 0) {
                self.inner
                    .check_disk_space_for_transfer(None, &record.save_dir, needed)
                    .await?;
            }
        }
        let mut state = self.inner.lock();
        state.open()?;
        if state.jobs.contains_key(&record.id) {
            return Ok(record.id);
        }
        state.db()?.save_record(&record)?;
        let starts_queued = record.status == TransferStatus::Queued;
        let id = self.register_http_job(&mut state, record);
        if starts_queued {
            self.inner.wake.notify_one();
        }
        Ok(id)
    }

    /// Return persisted HTTP validators `(etag, last_modified)` for a transfer, if any.
    pub fn transfer_validators(&self, id: &str) -> Option<(Option<String>, Option<String>)> {
        let state = self.inner.lock();
        let job = state.jobs.get(id)?;
        Some((
            job.record.validators.etag.clone(),
            job.record.validators.last_modified.clone(),
        ))
    }

    /// Return the configured expected SHA-256 digest for a transfer, if any.
    pub async fn expected_sha256(&self, id: &str) -> Option<String> {
        let state = self.inner.lock();
        state
            .jobs
            .get(id)
            .and_then(|job| job.record.expected_sha256.clone())
    }

    /// Import a partial HTTP transfer by attaching `part_path` as `.{new_id}.slipstream-part`
    /// (atomic same-volume move with copy+delete fallback) and seeding SQLite segment progress
    /// so resuming continues from `part_size_bytes` without re-downloading `0..part_size_bytes`.
    pub async fn import_partial_http_download(
        &self,
        mut request: AddHttpDownloadRequest,
        part_path: &Path,
        part_size_bytes: u64,
        etag: Option<String>,
        last_modified: Option<String>,
    ) -> Result<String> {
        request.start_paused = true;
        let mut record = self.new_http_record(request, ExtendedHttpOptions::default())?;
        if record.total.is_some_and(|total| part_size_bytes > total) {
            return Err(EngineError::InvalidRequest(
                "partial file size exceeds expected total size".into(),
            ));
        }
        {
            let state = self.inner.lock();
            state.open()?;
            if !state.queues.contains_key(&record.queue_id) {
                return Err(EngineError::NotFound(record.queue_id));
            }
            if state.jobs.contains_key(&record.id) {
                return Ok(record.id);
            }
        }
        tokio::fs::create_dir_all(&record.save_dir).await?;
        record.save_dir = tokio::fs::canonicalize(&record.save_dir).await?;
        let (dest_part, _) = record.paths()?;

        let src = part_path.to_path_buf();
        let dst = dest_part.clone();
        let total_opt = record.total;
        let seeded_bytes = total_opt
            .map(|total| part_size_bytes.min(total))
            .unwrap_or(part_size_bytes);

        let src_len = tokio::task::spawn_blocking({
            let src = src.clone();
            move || output::regular_file_length(&src)
        })
        .await??
        .ok_or_else(|| {
            EngineError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "partial file not found",
            ))
        })?;
        if src_len < seeded_bytes {
            return Err(EngineError::InvalidRequest(
                "partial file on disk is shorter than declared partial size".into(),
            ));
        }
        if total_opt.is_some_and(|total| src_len > total) {
            return Err(EngineError::InvalidRequest(
                "partial file on disk exceeds expected total size".into(),
            ));
        }

        struct CleanupPartOnDrop(Option<PathBuf>);
        impl CleanupPartOnDrop {
            fn disarm(&mut self) {
                self.0 = None;
            }
        }
        impl Drop for CleanupPartOnDrop {
            fn drop(&mut self) {
                if let Some(path) = self.0.take() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }

        let mut cleanup = CleanupPartOnDrop((src != dst).then(|| dest_part.clone()));

        tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            if src != dst && std::fs::rename(&src, &dst).is_err() {
                std::fs::copy(&src, &dst)?;
                let file = std::fs::OpenOptions::new().write(true).open(&dst)?;
                file.sync_all()?;
                let _ = std::fs::remove_file(&src);
            }
            if let Some(total) = total_opt {
                if seeded_bytes > 0 {
                    let file = std::fs::OpenOptions::new().write(true).open(&dst)?;
                    if file.metadata()?.len() < total {
                        file.set_len(total)?;
                    }
                    file.sync_all()?;
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| EngineError::Io(std::io::Error::other(e)))??;

        let mut segments = Segments::new();
        if let Some(total) = total_opt {
            if seeded_bytes > 0 && seeded_bytes <= total {
                let mut file = tokio::fs::File::open(&dest_part).await?;
                let boundary = output::checkpoint_boundary(&mut file, 0, seeded_bytes).await?;
                let mut seg = storage::Segment::new(
                    0,
                    0,
                    Some(total),
                    if seeded_bytes == total {
                        SegmentState::Completed
                    } else {
                        SegmentState::Paused
                    },
                );
                seg.cursor = seeded_bytes;
                seg.reserved_end = seeded_bytes;
                seg.sample_cursor = seeded_bytes;
                seg.durable = Some(storage::DurableProgress {
                    latest: boundary,
                    previous: None,
                });
                segments.insert(0, seg);
                record.ranges = true;
                record.validators = http::Validators {
                    etag_present: etag.is_some(),
                    etag,
                    etag_raw: None,
                    last_modified,
                };
            }
        }

        let mut state = self.inner.lock();
        state.open()?;
        if state.jobs.contains_key(&record.id) {
            cleanup.disarm();
            return Ok(record.id);
        }
        state
            .database
            .as_mut()
            .ok_or(EngineError::Closed)?
            .replace_segments(&record, &segments)?;
        cleanup.disarm();
        let id = record.id.clone();
        let status = record.status;
        state.jobs.insert(
            id.clone(),
            Job {
                limiter: Arc::new(Limiter::new(record.speed_limit_bps)),
                record,
                segments,
                connect_rtt_ms: None,
                connection: None,
            },
        );
        self.inner.status(&id, status);
        Ok(id)
    }

    /// Validate an HTTP request without registering a transfer or touching disk.
    pub fn preview_http_request(
        &self,
        request: &AddHttpDownloadRequest,
    ) -> Result<(String, String)> {
        let (source, filename) = self.http_source_and_filename(request)?;
        Ok((source.url.into(), filename))
    }

    fn http_source_and_filename(
        &self,
        request: &AddHttpDownloadRequest,
    ) -> Result<(Source, String)> {
        if request.mirror_urls.len() > 8 {
            return Err(EngineError::InvalidRequest(
                "at most 8 mirrors are supported".into(),
            ));
        }
        for mirror in &request.mirror_urls {
            http::validate_download_url(mirror, self.inner.config.allow_loopback)?;
        }
        let source = Source::new(
            &request.url,
            &request.headers,
            request.referrer.as_deref(),
            self.inner.config.allow_loopback,
        )?;
        browser_replay::validate(request, self.inner.config.allow_loopback)?;
        let filename = match request.filename.as_deref() {
            Some(filename) => sanitize_filename(filename)?,
            None => filename_from_url(&source.url),
        };
        Ok((source, filename))
    }

    /// Enqueue a batch in one transaction using a canonical download directory
    /// that the caller has already created and validated.
    ///
    /// Only the newly added items are queued; previously manually paused transfers
    /// in the same queue remain paused.
    pub fn add_http_batch(
        &self,
        urls: Vec<String>,
        referrer: Option<String>,
        save_dir: PathBuf,
        max_connections: u8,
    ) -> Result<()> {
        self.add_http_batch_to_queue(urls, referrer, save_dir, max_connections, None)?;
        Ok(())
    }

    /// Enqueue a batch into a specific queue (or the default queue when `None`),
    /// returning the created transfer IDs. Never unpauses previously manually paused
    /// transfers already sitting in the same queue.
    pub fn add_http_batch_to_queue(
        &self,
        urls: Vec<String>,
        referrer: Option<String>,
        save_dir: PathBuf,
        max_connections: u8,
        queue_id: Option<String>,
    ) -> Result<Vec<String>> {
        let target_queue = queue_id.clone().unwrap_or_else(|| DEFAULT_QUEUE.into());
        let mut records = urls
            .into_iter()
            .map(|url| {
                self.new_http_record(
                    AddHttpDownloadRequest {
                        url,
                        filename: None,
                        save_dir: None,
                        max_connections: Some(max_connections),
                        queue_id: queue_id.clone(),
                        headers: HashMap::new(),
                        referrer: referrer.clone(),
                        expected_sha256: None,
                        expected_size_bytes: None,
                        start_paused: false,
                        overwrite_existing: false,
                        ..AddHttpDownloadRequest::default()
                    },
                    ExtendedHttpOptions::default(),
                )
            })
            .collect::<Result<Vec<_>>>()?;
        if !save_dir.is_absolute() {
            return Err(EngineError::InvalidRequest(
                "expected an absolute batch save directory".into(),
            ));
        }
        for record in &mut records {
            record.save_dir.clone_from(&save_dir);
            record.paths()?;
        }
        let mut state = self.inner.lock();
        state.open()?;
        if !state.queues.contains_key(&target_queue) {
            return Err(EngineError::NotFound(target_queue));
        }
        state
            .database
            .as_mut()
            .ok_or(EngineError::Closed)?
            .save_records(&records)?;
        let mut ids = Vec::with_capacity(records.len());
        for record in records {
            ids.push(self.register_http_job(&mut state, record));
        }
        if !ids.is_empty() {
            self.inner.wake.notify_one();
        }
        Ok(ids)
    }

    fn new_http_record(
        &self,
        request: AddHttpDownloadRequest,
        options: ExtendedHttpOptions,
    ) -> Result<Record> {
        let (source, filename) = self.http_source_and_filename(&request)?;
        let expected_sha256 = checksum(request.expected_sha256, 64, "SHA-256")?;
        let expected_md5 = checksum(options.expected_md5, 32, "MD5")?;
        let queue_id = request.queue_id.unwrap_or_else(|| DEFAULT_QUEUE.into());
        let save_dir = request
            .save_dir
            .map(PathBuf::from)
            .unwrap_or_else(|| self.inner.config.default_download_dir.clone());
        let now = Utc::now();
        Ok(Record {
            browser_form_required: request.browser.form_body.is_some(),
            private_window: request.browser.private_window,
            protected_fields: None,
            request_fields_unavailable: false,
            browser: request.browser,
            id: options.transfer_id.unwrap_or_else(Uuid::new_v4).to_string(),
            filename,
            use_server_filename: request.filename.is_none(),
            source_domain: source.url.host_str().unwrap_or_default().to_owned(),
            source_url: source.url.to_string(),
            origin_page_url: request
                .origin_page_url
                .map(|url| {
                    http::validate_download_url(&url, self.inner.config.allow_loopback)
                        .map(String::from)
                })
                .transpose()?,
            resolved_page: false,
            mirror_urls: request.mirror_urls,
            representation_source: 0,
            expected_size_bytes: request.expected_size_bytes,
            duplicate_url_digest: None,
            save_dir,
            headers: request.headers,
            referrer: request
                .referrer
                .as_deref()
                .and_then(sanitize_http_url_credentials),
            expected_sha256,
            expected_md5,
            status: if request.start_paused || options.start_paused {
                TransferStatus::Paused
            } else {
                TransferStatus::Queued
            },
            total: request.expected_size_bytes,
            ranges: false,
            validators: Default::default(),
            max_connections: request
                .max_connections
                .unwrap_or(self.inner.config.default_connections)
                .clamp(1, 32),
            protocol: String::new(),
            queue_id,
            queue_paused: false,
            manually_paused: request.start_paused || options.start_paused,
            error: None,
            sha256_verified: None,
            commit_digest: None,
            speed_limit_bps: options.speed_limit_bps.filter(|rate| *rate > 0),
            overwrite_existing: request.overwrite_existing || options.overwrite_existing,
            output_superseded: false,
            description: options.description,
            created_at: now,
            updated_at: now,
        })
    }

    fn register_http_job(&self, state: &mut State, record: Record) -> String {
        let id = record.id.clone();
        let status = record.status;
        if status == TransferStatus::Queued {
            state.arm_queue(record.queue_id.clone());
        }
        state.jobs.insert(
            id.clone(),
            Job {
                limiter: Arc::new(Limiter::new(record.speed_limit_bps)),
                record,
                segments: Segments::new(),
                connect_rtt_ms: None,
                connection: None,
            },
        );
        self.inner.status(&id, status);
        id
    }

    /// Returns canonical URLs already represented by registered HTTP transfers.
    pub fn existing_download_urls<'a>(
        &self,
        urls: impl IntoIterator<Item = &'a str>,
    ) -> HashSet<String> {
        let state = self.inner.lock();
        let current = state
            .jobs
            .values()
            .filter_map(|job| duplicate_url(&job.record.source_url))
            .collect::<HashSet<_>>();
        let redacted = state
            .jobs
            .values()
            .filter_map(|job| job.record.duplicate_url_digest.as_deref())
            .collect::<HashSet<_>>();
        urls.into_iter()
            .filter(|raw| {
                duplicate_url(raw).is_some_and(|url| {
                    current.contains(&url)
                        || url.query().is_some()
                            && redacted.contains(duplicate_url_digest(&url).as_str())
                })
            })
            .map(str::to_owned)
            .collect()
    }

    pub fn find_duplicate(
        &self,
        raw_url: &str,
        save_dir: &Path,
        filename: &str,
    ) -> Option<DuplicateMatch> {
        let url = duplicate_url(raw_url);
        let url_digest = url.as_ref().map(duplicate_url_digest);
        let directory = save_dir.canonicalize().ok();
        let state = self.inner.lock();
        let job = state
            .jobs
            .values()
            .filter(|job| {
                job.record.status != TransferStatus::Canceled && !job.record.output_superseded
            })
            .filter_map(|job| {
                let url_match = if let Some(digest) = &job.record.duplicate_url_digest {
                    url_digest.as_ref() == Some(digest)
                } else {
                    url.is_some() && url == duplicate_url(&job.record.source_url)
                };
                let path_match = directory.as_ref().is_some_and(|directory| {
                    same_download_path(directory, &job.record.save_dir)
                        && same_download_path(Path::new(filename), Path::new(&job.record.filename))
                });
                (url_match || path_match).then_some((url_match, job))
            })
            .max_by_key(|(url_match, job)| (*url_match, job.record.created_at, &job.record.id))?
            .1;
        Some(DuplicateMatch {
            transfer_id: job.record.id.clone(),
            filename: job.record.filename.clone(),
            status: job.record.status,
            save_dir: job.record.save_dir.to_string_lossy().into_owned(),
            total_bytes: job.record.total,
            downloaded_bytes: job
                .segments
                .values()
                .map(|segment| segment.cursor - segment.start)
                .sum(),
        })
    }

    pub fn snapshot(&self, id: &str) -> Result<TransferSnapshot> {
        Ok(self.inner.lock().job(id)?.snapshot())
    }

    pub fn snapshots(&self) -> Vec<TransferSnapshot> {
        self.inner.lock().snapshots()
    }

    /// Hold while acting on HTTP output paths so a commit cannot replace them mid-operation.
    pub async fn lock_outputs(&self) -> OwnedMutexGuard<()> {
        Arc::clone(&self.inner.outputs).lock_owned().await
    }

    pub fn telemetry_batch(&self) -> TelemetryBatch {
        self.inner
            .lock()
            .telemetry_batch(self.inner.global_limiter.rate())
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<EngineEvent> {
        self.inner.events.subscribe()
    }

    pub fn subscribe_telemetry(&self) -> broadcast::Receiver<TelemetryBatch> {
        self.inner.telemetry.subscribe()
    }

    pub fn queue_configs(&self) -> Vec<QueueConfig> {
        let mut configs: Vec<_> = self.inner.lock().queues.values().cloned().collect();
        configs.sort_by(|a, b| a.id.cmp(&b.id));
        configs
    }

    pub async fn set_queue_config(&self, mut config: QueueConfig) -> Result<()> {
        if config.id.trim().is_empty() {
            return Err(EngineError::InvalidRequest("queue ID is empty".into()));
        }
        config.max_concurrent_downloads = config.max_concurrent_downloads.max(1);
        let mut state = self.inner.lock();
        state.open()?;
        state.db()?.save_queue(&config)?;
        state.update_queue_limiter(&config);
        state.queues.insert(config.id.clone(), config);
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Reconcile the configured queues as one transaction before changing
    /// scheduler state or interrupting any running transfer.
    pub fn sync_queue_configs(&self, configs: Vec<QueueConfig>) -> Result<()> {
        let mut queues = HashMap::new();
        for mut config in configs {
            if config.id.trim().is_empty() || queues.contains_key(&config.id) {
                return Err(EngineError::InvalidRequest(
                    "empty or duplicate queue ID".into(),
                ));
            }
            config.max_concurrent_downloads = config.max_concurrent_downloads.max(1);
            queues.insert(config.id.clone(), config);
        }
        if !queues.contains_key(DEFAULT_QUEUE) {
            return Err(EngineError::InvalidRequest("missing default queue".into()));
        }
        let mut state = self.inner.lock();
        state.open()?;
        if state.queues == queues {
            return Ok(());
        }
        let removed: Vec<_> = state
            .queues
            .keys()
            .filter(|id| !queues.contains_key(*id))
            .cloned()
            .collect();
        let mut updated = Vec::new();
        let mut stop = Vec::new();
        for job in state.jobs.values() {
            let current = &job.record;
            let mut record = current.clone();
            let running = state.running.get(&record.id);
            match queues.get(&record.queue_id) {
                None => {
                    record.queue_id = DEFAULT_QUEUE.into();
                    record.queue_paused = false;
                    if running.is_some_and(|run| {
                        !matches!(
                            run.desired,
                            Some(TransferStatus::Canceled | TransferStatus::Completed)
                        )
                    }) {
                        stop.push((record.id.clone(), TransferStatus::Paused, false));
                    }
                }
                Some(queue) if queue.paused && running.is_some_and(|run| run.desired.is_none()) => {
                    record.queue_paused = true;
                    record.manually_paused = false;
                    stop.push((record.id.clone(), TransferStatus::Paused, true));
                }
                Some(queue) if !queue.paused && record.queue_paused && !record.manually_paused => {
                    record.queue_paused = false;
                    if running.is_some_and(|run| run.desired == Some(TransferStatus::Paused)) {
                        stop.push((record.id.clone(), TransferStatus::Queued, false));
                    } else if running.is_none() && record.status == TransferStatus::Paused {
                        record.set_status(TransferStatus::Queued);
                    }
                }
                _ => continue,
            }
            record.updated_at = Utc::now();
            updated.push(record);
        }
        state
            .database
            .as_mut()
            .ok_or(EngineError::Closed)?
            .sync_queues(&queues, &removed, &updated)?;
        for id in removed {
            state.queue_limiters.remove(&id);
            state.disarm_queue(&id);
        }
        for config in queues.values() {
            state.update_queue_limiter(config);
        }
        state.queues = queues;
        for record in updated {
            let id = record.id.clone();
            if is_queued_work(record.status) {
                state.arm_queue(record.queue_id.clone());
            }
            let job = state.jobs.get_mut(&id).unwrap();
            let changed = job.record.status != record.status;
            let status = record.status;
            job.record = record;
            if changed {
                self.inner.status(&id, status);
            }
        }
        for (id, desired, is_queue_pause) in stop {
            let run = state.running.get_mut(&id).unwrap();
            run.desired = Some(desired);
            if is_queue_pause {
                run.queue_pause = true;
                run.manual_pause = false;
            }
            run.stop.send_replace(true);
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    pub async fn pause_queue(&self, queue_id: &str) -> Result<()> {
        let running_ids: Vec<String> = {
            let mut state = self.inner.lock();
            state.open()?;
            let mut cfg = state
                .queues
                .get(queue_id)
                .cloned()
                .ok_or_else(|| EngineError::NotFound(queue_id.into()))?;
            cfg.paused = true;
            state.db()?.save_queue(&cfg)?;
            state.queues.insert(queue_id.into(), cfg);
            state
                .running
                .keys()
                .filter(|id| state.jobs[*id].record.queue_id == queue_id)
                .cloned()
                .collect()
        };
        for id in running_ids {
            match self
                .stop_transfer_with_reason(&id, TransferStatus::Paused, PauseReason::Queue)
                .await
            {
                Ok(()) | Err(EngineError::InvalidState(_)) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub async fn resume_queue(&self, queue_id: &str) -> Result<()> {
        let mut state = self.inner.lock();
        state.open()?;
        let mut cfg = state
            .queues
            .get(queue_id)
            .cloned()
            .ok_or_else(|| EngineError::NotFound(queue_id.into()))?;
        cfg.paused = false;
        let now = Utc::now();
        let mut updated = Vec::new();
        for job in state.jobs.values() {
            // Preserve transfers that were manually paused by the user; only unpause
            // transfers that were paused by the queue or not marked manually_paused.
            if job.record.queue_id == queue_id
                && job.record.status == TransferStatus::Paused
                && !job.record.manually_paused
                && !job.record.request_fields_unavailable
            {
                let mut record = job.record.clone();
                record.set_status(TransferStatus::Queued);
                record.updated_at = now;
                updated.push(record);
            }
        }
        let has_queued_work = state
            .jobs
            .values()
            .any(|job| job.record.queue_id == queue_id && is_queued_work(job.record.status));
        {
            let db = state.database.as_mut().ok_or(EngineError::Closed)?;
            db.save_queue(&cfg)?;
            if !updated.is_empty() {
                db.save_records(&updated)?;
            }
        }
        state.queues.insert(queue_id.into(), cfg);
        for record in updated {
            let id = record.id.clone();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.record = record;
            }
            self.inner.status(&id, TransferStatus::Queued);
        }
        if has_queued_work {
            state.arm_queue(queue_id.into());
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Explicitly start/resume ALL paused transfers in `queue_id`, including those
    /// that were previously manually paused by the user.
    pub async fn resume_all_in_queue(&self, queue_id: &str) -> Result<usize> {
        let mut state = self.inner.lock();
        state.open()?;
        let mut cfg = state
            .queues
            .get(queue_id)
            .cloned()
            .ok_or_else(|| EngineError::NotFound(queue_id.into()))?;
        cfg.paused = false;
        let now = Utc::now();
        let mut updated = Vec::new();
        for job in state.jobs.values() {
            if job.record.queue_id == queue_id
                && job.record.status == TransferStatus::Paused
                && !job.record.request_fields_unavailable
            {
                let mut record = job.record.clone();
                record.set_status(TransferStatus::Queued);
                record.updated_at = now;
                updated.push(record);
            }
        }
        let resumed_count = updated.len();
        let has_queued_work = resumed_count > 0
            || state
                .jobs
                .values()
                .any(|job| job.record.queue_id == queue_id && is_queued_work(job.record.status));
        {
            let db = state.database.as_mut().ok_or(EngineError::Closed)?;
            db.save_queue(&cfg)?;
            if !updated.is_empty() {
                db.save_records(&updated)?;
            }
        }
        state.queues.insert(queue_id.into(), cfg);
        for record in updated {
            let id = record.id.clone();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.record = record;
            }
            self.inner.status(&id, TransferStatus::Queued);
        }
        if has_queued_work {
            state.arm_queue(queue_id.into());
        }
        self.inner.wake.notify_one();
        Ok(resumed_count)
    }

    pub async fn remove_queue(&self, queue_id: &str) -> Result<()> {
        if queue_id == DEFAULT_QUEUE {
            return Err(EngineError::InvalidRequest(
                "cannot remove the default queue".into(),
            ));
        }
        let running_ids: Vec<String> = {
            let mut state = self.inner.lock();
            state.open()?;
            let mut cfg = state
                .queues
                .get(queue_id)
                .cloned()
                .ok_or_else(|| EngineError::NotFound(queue_id.into()))?;
            cfg.paused = true;
            state.db()?.save_queue(&cfg)?;
            state.queues.insert(queue_id.into(), cfg);
            state
                .running
                .keys()
                .filter(|id| state.jobs[*id].record.queue_id == queue_id)
                .cloned()
                .collect()
        };
        for id in running_ids {
            match self.pause_transfer(&id).await {
                Ok(()) | Err(EngineError::InvalidState(_)) => {}
                Err(error) => return Err(error),
            }
        }
        let mut state = self.inner.lock();
        state.open()?;
        if !state.queues.contains_key(queue_id) {
            return Err(EngineError::NotFound(queue_id.into()));
        }
        let now = Utc::now();
        let mut updated = Vec::new();
        let mut arm_default = false;
        for job in state.jobs.values() {
            if job.record.queue_id == queue_id {
                let mut record = job.record.clone();
                record.queue_id = DEFAULT_QUEUE.into();
                record.updated_at = now;
                if is_queued_work(record.status) {
                    arm_default = true;
                }
                updated.push(record);
            }
        }
        {
            let db = state.database.as_mut().ok_or(EngineError::Closed)?;
            db.remove_queue(queue_id, &updated)?;
        }
        for record in updated {
            let id = record.id.clone();
            if let Some(job) = state.jobs.get_mut(&id) {
                job.record = record;
            }
        }
        state.queues.remove(queue_id);
        state.queue_limiters.remove(queue_id);
        state.disarm_queue(queue_id);
        if arm_default {
            state.arm_queue(DEFAULT_QUEUE.into());
        }
        self.inner.wake.notify_one();
        Ok(())
    }

    pub async fn assign_queue(&self, id: &str, queue_id: &str) -> Result<()> {
        self.assign_queue_batch(&[id.to_owned()], queue_id)?;
        Ok(())
    }

    pub fn assign_queue_batch(&self, ids: &[String], queue_id: &str) -> Result<usize> {
        let mut state = self.inner.lock();
        state.open()?;
        if !state.queues.contains_key(queue_id) {
            return Err(EngineError::NotFound(queue_id.into()));
        }
        let mut seen = HashSet::new();
        let now = Utc::now();
        let mut updated = Vec::new();
        let mut previous_queues = HashSet::new();
        for id in ids.iter().filter(|id| seen.insert(*id)) {
            if state.running.contains_key(id) {
                return Err(EngineError::InvalidState(
                    "pause the transfer before reassigning its queue",
                ));
            }
            let mut record = state.job(id)?.record.clone();
            if is_queued_work(record.status) {
                previous_queues.insert(record.queue_id.clone());
            }
            if record.queue_id != queue_id {
                record.queue_paused = false;
                record.queue_id = queue_id.into();
            }
            record.updated_at = now;
            updated.push(record);
        }
        let count = updated.len();
        if count == 0 {
            return Ok(0);
        }
        state
            .database
            .as_mut()
            .ok_or(EngineError::Closed)?
            .save_records(&updated)?;
        for record in updated {
            if is_queued_work(record.status) {
                state.arm_queue(queue_id.into());
            }
            let id = record.id.clone();
            state.jobs.get_mut(&id).unwrap().record = record;
        }
        let occupied: HashSet<_> = state
            .jobs
            .values()
            .filter(|job| is_queued_work(job.record.status))
            .map(|job| job.record.queue_id.clone())
            .collect();
        for previous in previous_queues.difference(&occupied) {
            state.disarm_queue(previous);
        }
        self.inner.wake.notify_one();
        Ok(count)
    }

    pub fn set_scheduling_paused(&self, paused: bool) {
        let mut state = self.inner.lock();
        if state.scheduling_paused != paused {
            state.scheduling_paused = paused;
            self.inner.wake.notify_one();
        }
    }

    pub async fn set_max_concurrent_downloads(&self, maximum: usize) -> Result<()> {
        let mut state = self.inner.lock();
        state.open()?;
        state.concurrency = maximum.max(1);
        self.inner.wake.notify_one();
        Ok(())
    }

    pub async fn set_global_speed_limit(&self, bps: Option<u64>) -> Result<()> {
        let state = self.inner.lock();
        state.open()?;
        if self.inner.global_limiter.rate() != bps.filter(|&rate| rate > 0) {
            self.inner.global_limiter.set(bps);
        }
        Ok(())
    }

    pub async fn set_transfer_speed_limit(&self, id: &str, bps: Option<u64>) -> Result<()> {
        let mut state = self.inner.lock();
        state.open()?;
        let (db, job) = state.job_mut(id)?;
        let mut record = job.record.clone();
        record.speed_limit_bps = bps.filter(|rate| *rate > 0);
        db.save_record(&record)?;
        job.limiter.set(record.speed_limit_bps);
        job.record = record;
        Ok(())
    }

    /// Dynamically adjust a transfer's maximum connection count (clamped to `1..=32`).
    /// For a running ranged download, increasing immediately permits additional segment splits,
    /// while decreasing gracefully retires excess workers after saving durable checkpoints.
    pub fn set_transfer_connections(&self, id: &str, max_connections: u8) -> Result<u8> {
        let clamped = max_connections.clamp(1, 32);
        let mut state = self.inner.lock();
        state.open()?;
        let (db, job) = state.job_mut(id)?;
        let mut record = job.record.clone();
        record.max_connections = clamped;
        record.updated_at = Utc::now();
        db.save_record(&record)?;
        job.record = record;
        if let Some(run) = state.running.get(id) {
            run.max_connections.send_replace(clamped);
        }
        Ok(clamped)
    }

    pub async fn refresh_download_address(&self, request: RefreshDownloadUrlRequest) -> Result<()> {
        let source = Source::new(
            &request.new_url,
            &request.headers,
            request.referrer.as_deref(),
            self.inner.config.allow_loopback,
        )?;
        let id = &request.transfer_id;
        let mut state = self.inner.lock();
        state.open()?;
        let (db, job) = state.job_mut(id)?;
        if !matches!(
            job.record.status,
            TransferStatus::Paused | TransferStatus::Failed
        ) {
            return Err(EngineError::InvalidState(
                "transfer must be paused or failed to refresh its URL",
            ));
        }
        let mut record = job.record.clone();
        record.source_domain = source.url.host_str().unwrap_or_default().to_owned();
        record.source_url = source.url.to_string();
        record.resolved_page = false;
        if record.request_fields_unavailable {
            record.origin_page_url = None;
            record.mirror_urls.clear();
        }
        record.protected_fields = None;
        record.request_fields_unavailable = false;
        record.headers = request.headers;
        record.referrer = request
            .referrer
            .as_deref()
            .and_then(sanitize_http_url_credentials);
        let changed = record.status == TransferStatus::Failed;
        record.set_status(TransferStatus::Paused);
        if changed {
            let mut segments = job.segments.clone();
            for segment in segments.values_mut() {
                segment.settled(SegmentState::Paused);
            }
            db.replace_segments(&record, &segments)?;
            job.segments = segments;
        } else {
            db.save_record(&record)?;
        }
        job.record = record;
        if changed {
            self.inner.status(id, TransferStatus::Paused);
        }
        Ok(())
    }

    pub async fn pause_transfer(&self, id: &str) -> Result<()> {
        self.stop_transfer_with_reason(id, TransferStatus::Paused, PauseReason::Manual)
            .await
    }

    /// Pause a transfer on behalf of background automation (such as schedule
    /// windows or bandwidth guards) without marking `manually_paused = true`.
    pub async fn pause_transfer_for_automation(&self, id: &str) -> Result<()> {
        self.stop_transfer_with_reason(id, TransferStatus::Paused, PauseReason::Automation)
            .await
    }

    pub async fn cancel_transfer(&self, id: &str) -> Result<()> {
        self.stop_transfer_with_reason(id, TransferStatus::Canceled, PauseReason::None)
            .await
    }

    /// Publish the bytes already saved from an active unknown-size stream.
    pub async fn stop_and_keep(&self, id: &str) -> Result<()> {
        self.stop_transfer_with_reason(id, TransferStatus::Completed, PauseReason::None)
            .await
    }

    pub async fn keep_partial(&self, id: &str) -> Result<()> {
        self.stop_and_keep(id).await
    }
    /// Remove credentials from a terminal row, including records from older versions.
    pub fn scrub_transfer_credentials(&self, id: &str) -> Result<()> {
        let mut state = self.inner.lock();
        state.open()?;
        let (db, job) = state.job_mut(id)?;
        if !matches!(
            job.record.status,
            TransferStatus::Completed | TransferStatus::Canceled
        ) {
            return Err(EngineError::InvalidState("transfer has not finished"));
        }
        let mut record = job.record.clone();
        scrub_record_credentials(&mut record);
        db.save_record(&record)?;
        job.record = record;
        Ok(())
    }

    async fn stop_transfer_with_reason(
        &self,
        id: &str,
        target: TransferStatus,
        reason: PauseReason,
    ) -> Result<()> {
        let mut done = {
            let mut state = self.inner.lock();
            state.open()?;
            let current = state.job(id)?.record.status;
            if target == TransferStatus::Completed {
                let job = state.job(id)?;
                if current != TransferStatus::Active
                    || job.record.total.is_some()
                    || job.record.ranges
                    || !job
                        .segments
                        .values()
                        .any(|segment| segment.cursor > segment.start)
                    || !state
                        .running
                        .get(id)
                        .is_some_and(|run| run.desired.is_none() || run.desired == Some(target))
                {
                    return Err(EngineError::InvalidState(
                        "stop and keep requires an active unknown-size stream with saved bytes",
                    ));
                }
            }
            let manual_pause = target == TransferStatus::Paused && reason == PauseReason::Manual;
            let queue_pause = target == TransferStatus::Paused && reason == PauseReason::Queue;
            if current == target {
                if target == TransferStatus::Paused && manual_pause {
                    let (db, job) = state.job_mut(id)?;
                    if !job.record.manually_paused || job.record.queue_paused {
                        let mut record = job.record.clone();
                        record.manually_paused = true;
                        record.queue_paused = false;
                        db.save_record(&record)?;
                        job.record = record;
                    }
                }
                return Ok(());
            }
            if state.job(id)?.record.queue_paused && !queue_pause {
                let (db, job) = state.job_mut(id)?;
                let mut record = job.record.clone();
                record.queue_paused = false;
                db.save_record(&record)?;
                job.record = record;
            }
            if matches!(
                current,
                TransferStatus::Completed | TransferStatus::Canceled
            ) {
                return Err(EngineError::InvalidState("transfer has already finished"));
            }
            if let Some(control) = state.running.get_mut(id) {
                if !matches!(
                    control.desired,
                    Some(TransferStatus::Canceled | TransferStatus::Completed)
                ) {
                    control.desired = Some(target);
                    if manual_pause {
                        control.manual_pause = true;
                        control.queue_pause = false;
                    } else if queue_pause && !control.manual_pause {
                        control.queue_pause = true;
                    }
                }
                control.stop.send_replace(true);
                control.done.subscribe()
            } else {
                let (db, job) = state.job_mut(id)?;
                save_status_with_flags(db, job, target, None, manual_pause, queue_pause)?;
                if target == TransferStatus::Canceled {
                    let queue = job.record.queue_id.clone();
                    state.mark_queue_incomplete(queue);
                }
                self.inner.status(id, target);
                self.inner.wake.notify_one();
                return Ok(());
            }
        };
        let outcome = done.wait_for(Option::is_some).await;
        match outcome.ok().and_then(|value| value.clone()) {
            Some(Ok(final_status)) if final_status == target => Ok(()),
            Some(Ok(TransferStatus::Completed | TransferStatus::Canceled)) => {
                Err(EngineError::InvalidState("transfer has already finished"))
            }
            Some(Ok(_)) if target == TransferStatus::Completed => {
                let state = self.inner.lock();
                let record = &state.job(id)?.record;
                Err(EngineError::InvalidRequest(
                    record
                        .error
                        .clone()
                        .unwrap_or_else(|| "stream could not be finalized".into()),
                ))
            }
            Some(Ok(_)) => Ok(()),
            Some(Err(message)) => Err(EngineError::InvalidRequest(message)),
            None => Err(EngineError::Closed),
        }
    }

    pub async fn resume_transfer(&self, id: &str) -> Result<()> {
        let disk_check = {
            let state = self.inner.lock();
            state.open()?;
            let job = state.job(id)?;
            if job.record.request_fields_unavailable {
                return Err(EngineError::InvalidState(storage::REFRESH_REQUEST_DETAILS));
            }
            if !matches!(
                job.record.status,
                TransferStatus::Paused | TransferStatus::Failed
            ) {
                return Err(EngineError::InvalidState(
                    "transfer must be paused or failed to resume",
                ));
            }
            let downloaded: u64 = job
                .segments
                .values()
                .map(|segment| segment.cursor.saturating_sub(segment.start))
                .sum();
            let part_path = job.record.paths().map(|(part, _)| part).ok();
            job.record
                .total
                .map(|total| (job.record.save_dir.clone(), part_path, total, downloaded))
        };
        if let Some((save_dir, part_path, total, downloaded)) = disk_check {
            let part_len = if let Some(path) = part_path {
                tokio::task::spawn_blocking(move || {
                    output::regular_file_length(&path).ok().flatten()
                })
                .await?
            } else {
                None
            };
            let needed =
                output::additional_bytes_needed(total, downloaded, part_len, cfg!(windows));
            if needed > 0 {
                self.inner
                    .check_disk_space_for_transfer(Some(id), &save_dir, needed)
                    .await?;
            }
        }
        let mut state = self.inner.lock();
        state.open()?;
        let (db, job) = state.job_mut(id)?;
        if job.record.request_fields_unavailable {
            return Err(EngineError::InvalidState(storage::REFRESH_REQUEST_DETAILS));
        }
        if !matches!(
            job.record.status,
            TransferStatus::Paused | TransferStatus::Failed
        ) {
            return Err(EngineError::InvalidState(
                "transfer must be paused or failed to resume",
            ));
        }
        let mut record = job.record.clone();
        record.set_status(TransferStatus::Queued);
        db.save_record(&record)?;
        let queue_id = record.queue_id.clone();
        job.record = record;
        state.arm_queue(queue_id);
        self.inner.status(id, TransferStatus::Queued);
        self.inner.wake.notify_one();
        Ok(())
    }

    /// Pause active transfers, wait for their writes to settle, and close SQLite.
    /// Queued transfers retain their queue positions and can start on reopen.
    pub async fn shutdown(&self) -> Result<()> {
        self.inner.request_shutdown();
        let mut supervisor = self.runtime.supervisor.lock().await;
        if let Some(task) = supervisor.as_mut() {
            let outcome = task.await;
            *supervisor = None;
            outcome??;
        }
        Ok(())
    }
}

fn duplicate_url(raw: &str) -> Option<url::Url> {
    let mut url = validate_http_url(raw).ok()?;
    url.set_fragment(None);
    Some(url)
}

fn duplicate_url_digest(url: &url::Url) -> String {
    hex::encode(Sha256::digest(url.as_str()))
}

#[cfg(windows)]
fn same_download_path(left: &Path, right: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn CompareStringOrdinal(
            left: *const u16,
            left_len: i32,
            right: *const u16,
            right_len: i32,
            ignore_case: i32,
        ) -> i32;
    }
    let left = left.as_os_str().encode_wide().collect::<Vec<_>>();
    let right = right.as_os_str().encode_wide().collect::<Vec<_>>();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    const CSTR_EQUAL: i32 = 2;
    unsafe {
        CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) == CSTR_EQUAL
    }
}

#[cfg(not(windows))]
fn same_download_path(left: &Path, right: &Path) -> bool {
    left == right
}

fn checksum(value: Option<String>, len: usize, label: &str) -> Result<Option<String>> {
    value
        .map(|value| {
            let value = value.trim();
            if value.len() != len || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(EngineError::InvalidRequest(format!(
                    "invalid {label} digest"
                )));
            }
            Ok(value.to_ascii_lowercase())
        })
        .transpose()
}

fn is_queued_work(status: TransferStatus) -> bool {
    matches!(
        status,
        TransferStatus::Queued
            | TransferStatus::Probing
            | TransferStatus::Active
            | TransferStatus::Paused
    )
}

fn save_status_with_flags(
    db: &mut Database,
    job: &mut Job,
    status: TransferStatus,
    error: Option<String>,
    manual_pause: bool,
    queue_pause: bool,
) -> Result<()> {
    let mut record = job.record.clone();
    let mut segments = job.segments.clone();
    record.set_status(status);
    if status == TransferStatus::Paused {
        if manual_pause {
            record.manually_paused = true;
            record.queue_paused = false;
        } else if queue_pause {
            record.queue_paused = true;
            record.manually_paused = false;
        }
    }
    record.error = error;
    if status == TransferStatus::Canceled {
        scrub_record_credentials(&mut record);
    }
    let segment_state = if status == TransferStatus::Failed {
        SegmentState::Error
    } else {
        SegmentState::Paused
    };
    for segment in segments.values_mut() {
        segment.settled(segment_state);
    }
    db.replace_segments(&record, &segments)?;
    job.record = record;
    job.segments = segments;
    Ok(())
}

fn save_completed(db: &mut Database, jobs: &mut HashMap<String, Job>, id: &str) -> Result<()> {
    let mut record = jobs[id].record.clone();
    let mut segments = jobs[id].segments.clone();
    record.set_status(TransferStatus::Completed);
    record.commit_digest = None;
    scrub_record_credentials(&mut record);
    for segment in segments.values_mut() {
        segment.settled(SegmentState::Paused);
    }

    let mut superseded = Vec::new();
    if record.overwrite_existing {
        for job in jobs.values_mut() {
            let old = &mut job.record;
            if old.id != id
                && old.status == TransferStatus::Completed
                && !old.output_superseded
                && same_download_path(&old.save_dir, &record.save_dir)
                && same_download_path(Path::new(&old.filename), Path::new(&record.filename))
            {
                // Keep the old output inaccessible in memory even if saving fails after the move.
                old.output_superseded = true;
                old.sha256_verified = None;
                superseded.push(old.clone());
            }
        }
    }
    db.replace_segments_with_records(&record, &segments, &superseded)?;
    let job = jobs.get_mut(id).expect("completed transfer exists");
    job.record = record;
    job.segments = segments;
    Ok(())
}

fn scrub_record_credentials(record: &mut Record) {
    record.browser = Default::default();
    record.headers.clear();
    record.referrer = None;
    record.origin_page_url = None;
    record.protected_fields = None;
    record.request_fields_unavailable = false;
    if record.duplicate_url_digest.is_none() {
        // Retain exact duplicate matching after redacting a signed query string.
        record.duplicate_url_digest = duplicate_url(&record.source_url)
            .filter(|url| url.query().is_some())
            .as_ref()
            .map(duplicate_url_digest);
    }
    record.source_url = storage::redact_request_url(&record.source_url);
    if record.private_window {
        record.mirror_urls.clear();
    } else {
        for mirror in &mut record.mirror_urls {
            *mirror = storage::redact_request_url(mirror);
        }
        record.mirror_urls.retain(|url| !url.is_empty());
    }
}

struct ReservationInput {
    save_dir: PathBuf,
    part_path: Option<PathBuf>,
    total: u64,
    downloaded: u64,
}

fn build_disk_reservations(inputs: Vec<ReservationInput>) -> Vec<output::DiskReservation> {
    inputs
        .into_iter()
        .filter_map(|input| {
            let part_len = input
                .part_path
                .as_deref()
                .and_then(|path| output::regular_file_length(path).ok().flatten());
            let remaining_bytes = output::additional_bytes_needed(
                input.total,
                input.downloaded,
                part_len,
                cfg!(windows),
            );
            (remaining_bytes > 0).then(|| output::DiskReservation {
                volume_key: output::storage_volume_key(&input.save_dir),
                remaining_bytes,
            })
        })
        .collect()
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    fn collect_reservation_inputs(&self, exclude_id: Option<&str>) -> Vec<ReservationInput> {
        let state = self.lock();
        state
            .jobs
            .values()
            .filter(|job| {
                exclude_id != Some(job.record.id.as_str())
                    && matches!(
                        job.record.status,
                        TransferStatus::Queued | TransferStatus::Probing | TransferStatus::Active
                    )
            })
            .filter_map(|job| {
                let total = job.record.total?;
                let downloaded: u64 = job
                    .segments
                    .values()
                    .map(|segment| segment.cursor.saturating_sub(segment.start))
                    .sum();
                Some(ReservationInput {
                    save_dir: job.record.save_dir.clone(),
                    part_path: job.record.paths().map(|(part, _)| part).ok(),
                    total,
                    downloaded,
                })
            })
            .collect()
    }

    fn collect_active_reservations(
        &self,
        exclude_id: Option<&str>,
    ) -> Vec<output::DiskReservation> {
        build_disk_reservations(self.collect_reservation_inputs(exclude_id))
    }

    pub(crate) async fn check_disk_space_for_transfer(
        &self,
        exclude_id: Option<&str>,
        save_dir: &Path,
        needed_bytes: u64,
    ) -> Result<()> {
        if needed_bytes == 0 {
            return Ok(());
        }
        let inputs = self.collect_reservation_inputs(exclude_id);
        let target_dir = save_dir.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let free_bytes = match output::available_disk_space(&target_dir) {
                Ok(free) => free,
                Err(error) if error.kind() == std::io::ErrorKind::Unsupported => return Ok(()),
                Err(error) => return Err(EngineError::Io(error)),
            };
            let target_volume = output::storage_volume_key(&target_dir);
            let reservations = build_disk_reservations(inputs);
            output::check_disk_space_with_reservations(
                free_bytes,
                &target_volume,
                needed_bytes,
                &reservations,
            )
        })
        .await?
    }

    fn status(&self, id: &str, status: TransferStatus) {
        let _ = self.events.send(EngineEvent::StatusChanged {
            transfer_id: id.to_owned(),
            status,
        });
    }

    fn request_shutdown(&self) {
        let mut state = self.lock();
        state.closing = true;
        for run in state.running.values_mut() {
            if run.desired.is_none() {
                run.desired = Some(TransferStatus::Paused);
            }
            run.stop.send_replace(true);
        }
        self.wake.notify_one();
    }

    async fn supervise(self: Arc<Self>) -> Result<()> {
        let mut runs = JoinSet::new();
        let mut timer = tokio::time::interval(TELEMETRY_PERIOD);
        timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_sample = Instant::now();
        let mut failure = None;
        loop {
            if let Err(error) = self.schedule(&mut runs) {
                failure = Some(error);
                self.request_shutdown();
            }
            if self.lock().closing && runs.is_empty() {
                break;
            }
            tokio::select! {
                _ = self.wake.notified() => {}
                _ = timer.tick() => {
                    let now = Instant::now();
                    self.sample(now.duration_since(last_sample));
                    last_sample = now;
                }
                Some(finished) = runs.join_next_with_id(), if !runs.is_empty() => {
                    if let Err(error) = self.finish_run(finished) {
                        failure = Some(error);
                        self.request_shutdown();
                    }
                }
            }
        }
        let db = self.lock().database.take();
        if let Some(db) = db {
            tokio::task::spawn_blocking(move || db.checkpoint(true)).await??;
        }
        failure.map_or(Ok(()), Err)
    }

    fn schedule(self: &Arc<Self>, runs: &mut JoinSet<Result<OwnedMutexGuard<()>>>) -> Result<()> {
        let mut state = self.lock();
        if state.closing {
            return Ok(());
        }
        let mut occupancy: HashMap<_, usize> = HashMap::new();
        for id in state.running.keys() {
            *occupancy
                .entry(state.jobs[id].record.queue_id.clone())
                .or_default() += 1;
        }
        let mut candidates: Vec<_> = state
            .jobs
            .values()
            .filter(|job| {
                job.record.status == TransferStatus::Queued
                    && !job.record.manually_paused
                    && !state.running.contains_key(&job.record.id)
            })
            .map(|job| (job.record.created_at, job.record.id.clone()))
            .collect();
        candidates.sort();
        for (_, id) in candidates {
            if state.scheduling_paused || runs.len() >= state.concurrency {
                break;
            }
            let queue = state.jobs[&id].record.queue_id.clone();
            if state.queues.get(&queue).is_some_and(|cfg| cfg.paused) {
                continue;
            }
            let occupied = occupancy.entry(queue.clone()).or_default();
            if *occupied >= state.queues[&queue].max_concurrent_downloads {
                continue;
            }
            let (db, job) = state.job_mut(&id)?;
            let mut record = job.record.clone();
            let initial_connections = record.max_connections;
            record.set_status(TransferStatus::Probing);
            db.save_record(&record)?;
            job.record = record;
            let (stop, signal) = watch::channel(false);
            let (done, _) = watch::channel(None);
            let (max_connections_tx, max_connections_rx) = watch::channel(initial_connections);
            let engine = Arc::clone(self);
            let transfer_id = id.clone();
            let task = runs.spawn(async move {
                engine
                    .download(&transfer_id, signal, max_connections_rx)
                    .await
            });
            state.running.insert(
                id.clone(),
                RunControl {
                    task: task.id(),
                    stop,
                    done,
                    desired: None,
                    manual_pause: false,
                    queue_pause: false,
                    max_connections: max_connections_tx,
                },
            );
            *occupied += 1;
            self.status(&id, TransferStatus::Probing);
        }
        let pending: HashSet<_> = state
            .jobs
            .values()
            .filter(|job| is_queued_work(job.record.status))
            .map(|job| job.record.queue_id.clone())
            .collect();
        let drained: Vec<_> = state.armed_queues.difference(&pending).cloned().collect();
        for queue_id in drained {
            state.armed_queues.remove(&queue_id);
            let action = if state.incomplete_queues.remove(&queue_id) {
                PostQueueAction::None
            } else {
                state.queues[&queue_id].post_action
            };
            let _ = self
                .events
                .send(EngineEvent::QueueDrained { queue_id, action });
        }
        Ok(())
    }

    fn finish_run(
        &self,
        outcome: std::result::Result<(Id, Result<OwnedMutexGuard<()>>), tokio::task::JoinError>,
    ) -> Result<()> {
        let (task, result) = match outcome {
            Ok(outcome) => outcome,
            Err(error) => (error.id(), Err(error.into())),
        };
        let mut state = self.lock();
        let id = state
            .running
            .iter()
            .find(|(_, run)| run.task == task)
            .map(|(id, _)| id.clone())
            .ok_or(EngineError::InvalidState(
                "finished transfer has no run control",
            ))?;
        let run = state.running.remove(&id).unwrap();
        let (status, saved) = match result {
            Ok(_output_guard) => {
                let State { database, jobs, .. } = &mut *state;
                let db = database.as_mut().ok_or(EngineError::Closed)?;
                (TransferStatus::Completed, save_completed(db, jobs, &id))
            }
            Err(error) => {
                let (status, error) = match (run.desired, error) {
                    (Some(TransferStatus::Completed), error) => {
                        (TransferStatus::Failed, Some(error.to_string()))
                    }
                    (Some(desired), _) => (desired, None),
                    (_, EngineError::Interrupted) => (TransferStatus::Paused, None),
                    (_, error) => (TransferStatus::Failed, Some(error.to_string())),
                };
                let (db, job) = state.job_mut(&id)?;
                (
                    status,
                    save_status_with_flags(
                        db,
                        job,
                        status,
                        error,
                        run.manual_pause,
                        run.queue_pause,
                    ),
                )
            }
        };
        if let Err(err) = saved {
            let _ = run.done.send_replace(Some(Err(err.to_string())));
            return Err(err);
        }
        if matches!(status, TransferStatus::Canceled | TransferStatus::Failed) {
            let queue = state.jobs[&id].record.queue_id.clone();
            state.mark_queue_incomplete(queue);
        }
        self.status(&id, status);
        if state.running.is_empty() && self.telemetry.receiver_count() > 0 {
            let _ = self
                .telemetry
                .send(state.telemetry_batch(self.global_limiter.rate()));
        }
        let _ = run.done.send_replace(Some(Ok(status)));
        Ok(())
    }

    fn sample(&self, elapsed: Duration) {
        let mut state = self.lock();
        if state.running.is_empty() {
            return;
        }
        let seconds = elapsed.as_secs_f64().max(f64::EPSILON);
        for job in state.jobs.values_mut() {
            for segment in job.segments.values_mut() {
                let moved = segment.cursor.saturating_sub(segment.sample_cursor);
                segment.sample_cursor = segment.cursor;
                if segment.state == SegmentState::Active {
                    segment.active_samples = segment.active_samples.saturating_add(1);
                    if moved > 0 {
                        segment.speed_measured = true;
                    }
                    let rate = moved as f64 / seconds;
                    segment.speed = (segment.speed as f64 * 0.7 + rate * 0.3) as u64;
                }
            }
        }
        if self.telemetry.receiver_count() > 0 {
            let _ = self
                .telemetry
                .send(state.telemetry_batch(self.global_limiter.rate()));
        }
    }
}

impl State {
    fn snapshots(&self) -> Vec<TransferSnapshot> {
        let mut snapshots: Vec<_> = self.jobs.values().map(Job::snapshot).collect();
        snapshots.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
        snapshots
    }

    fn telemetry_batch(&self, speed_limit_bps: Option<u64>) -> TelemetryBatch {
        let mut transfers = self.snapshots();
        for transfer in &mut transfers {
            transfer.source_url = storage::redact_request_url(&transfer.source_url);
        }
        TelemetryBatch {
            aggregate_down_bps: transfers
                .iter()
                .map(|snapshot| snapshot.download_speed_bps)
                .sum(),
            aggregate_up_bps: 0,
            active_count: self.running.len() as u32,
            active_threads: transfers
                .iter()
                .map(|snapshot| u32::from(snapshot.active_connections))
                .sum(),
            speed_limit_bps,
            transfers,
            timestamp: Utc::now(),
        }
    }
}

impl Job {
    fn snapshot(&self) -> TransferSnapshot {
        let record = &self.record;
        let downloaded_bytes = self.segments.values().map(|s| s.cursor - s.start).sum();
        let download_speed_bps = self.segments.values().map(|s| s.speed).sum();
        let eta_seconds = record.total.and_then(|total| {
            (download_speed_bps != 0).then(|| {
                total
                    .saturating_sub(downloaded_bytes)
                    .div_ceil(download_speed_bps)
            })
        });
        let mut segments: Vec<_> = self
            .segments
            .values()
            .map(|s| SegmentSnapshot {
                index: s.index,
                start_byte: s.start,
                end_byte: s.end.unwrap_or(s.cursor),
                downloaded_bytes: s.cursor - s.start,
                speed_bps: s.speed,
                state: s.state,
            })
            .collect();
        segments.sort_by_key(|segment| segment.start_byte);
        TransferSnapshot {
            id: record.id.clone(),
            kind: TransferKind::Http,
            status: record.status,
            filename: record.filename.clone(),
            source_url: if record.private_window {
                storage::redact_request_url(&record.source_url)
            } else {
                record.source_url.clone()
            },
            source_domain: record.source_domain.clone(),
            save_dir: record.save_dir.to_string_lossy().into_owned(),
            total_bytes: record.total,
            downloaded_bytes,
            uploaded_bytes: 0,
            download_speed_bps,
            upload_speed_bps: 0,
            eta_seconds,
            active_connections: segments
                .iter()
                .filter(|s| s.state == SegmentState::Active)
                .count() as u16,
            max_connections: record.max_connections,
            active_peers: 0,
            seed_count: None,
            protocol_label: record.protocol.clone(),
            format_tags: Vec::new(),
            media_phase: None,
            ui_segments: project(&self.segments, record.total, record.status),
            segments,
            sha256_verified: record.sha256_verified,
            output_superseded: record.output_superseded,
            resumable: record.ranges
                && record.total.is_some()
                && record.validators.if_range().is_some(),
            queue_id: record.queue_id.clone(),
            error_message: if record.request_fields_unavailable {
                Some(storage::REFRESH_REQUEST_DETAILS.into())
            } else {
                record.error.clone()
            },
            completion_notice: None,
            playlist_id: None,
            playlist_title: None,
            playlist_paused: None,
            playlist_index: None,
            playlist_total: None,
            speed_limit_bps: record.speed_limit_bps,
            connect_rtt_ms: self.connect_rtt_ms,
            connection: self.connection,
            description: record.description.clone(),
            category_id: None,
            tags: Vec::new(),
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

fn project(
    segments: &Segments,
    total: Option<u64>,
    status: TransferStatus,
) -> [f32; UI_SEGMENT_COUNT] {
    // Scale byte offsets so every UI bin has the same width even for tiny files.
    let fill = if status == TransferStatus::Completed {
        1.0
    } else {
        0.0
    };
    let Some(total) = total.filter(|total| *total > 0).map(u128::from) else {
        return [fill; UI_SEGMENT_COUNT];
    };
    std::array::from_fn(|index| {
        let left = total * index as u128;
        let right = left + total;
        let overlap: u128 = segments
            .values()
            .map(|segment| {
                let start = u128::from(segment.start) * UI_SEGMENT_COUNT as u128;
                let cursor = u128::from(segment.cursor) * UI_SEGMENT_COUNT as u128;
                cursor.min(right).saturating_sub(start.max(left))
            })
            .sum();
        (overlap as f64 / total as f64).min(1.0) as f32
    })
}

pub fn engine_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
