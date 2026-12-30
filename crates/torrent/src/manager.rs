pub(crate) mod claims;
mod persistence;
mod relocation;
mod telemetry;

use crate::{
    blocklist::Blocklist,
    error::session_error,
    exclude::{ExcludedFilePatterns, FileExclusionEvaluation},
    magnet::{
        is_magnet_or_info_hash_source, normalize_torrent_source, parse_magnet_uri_with_loopback,
    },
    metadata::{
        parse_torrent_bytes_with_loopback, parse_wire_metadata_with_loopback,
        validate_relative_path,
    },
    ownership::{cleanup_created_dirs, PayloadFiles, TorrentOwnershipStore},
    parse_torrent_bytes,
    peers::{parse_peer_addr, validate_peer_ip},
    speed::SpeedSmoother,
    storage::{
        is_link, open_regular_file, payload_identity, reject_existing_links, remove_owned_payload,
        validate_local_path, validate_output, validate_save_directory, FileHandleCache,
        LiveStorageHandle, PayloadDeleter, SharedBitmap, SharedPathOverrides, TorrentAccess,
    },
    trackers::{self, validated_tracker_urls},
    ConfinedStorageFactory, ParsedMagnet, PieceBitmap, TorrentError, TorrentMetadata,
    MAX_TORRENT_BYTES,
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use librqbit::{
    api::TorrentIdOrHash, limits::LimitsConfig, AddTorrent, AddTorrentOptions, AddTorrentResponse,
    ManagedTorrent, Session, SessionOptions,
};
use serde::{Deserialize, Serialize};
use slipstream_protocol::{
    safe_join_under, AddTorrentRequest, PathSecurityError, TorrentFileEntry, TorrentPeerSummary,
    TorrentPreviewResult, TransferSnapshot,
};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock},
    task::JoinHandle,
    time,
};
use tokio_util::sync::CancellationToken;
use url::Url;

pub use telemetry::TorrentStatsReport;

const RATE_LIMIT_WAIT: Duration = Duration::from_secs(2);

/// Per-file download priority for BitTorrent piece scheduling.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum FilePriority {
    Skip = 0,
    #[default]
    Normal = 1,
    High = 2,
    Maximum = 3,
}

/// Snapshot of a torrent file entry including its effective [`FilePriority`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentFileSnapshot {
    pub index: usize,
    pub relative_path: String,
    pub size_bytes: u64,
    pub downloaded_bytes: u64,
    pub selected: bool,
    pub priority: FilePriority,
    #[serde(default)]
    pub excluded_by_pattern: bool,
    #[serde(default)]
    pub matched_exclusion_pattern: Option<String>,
}

/// BitTorrent Message Stream Encryption / Protocol Encryption (MSE/PE) preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolEncryptionMode {
    Disabled,
    #[default]
    Enabled,
    Required,
}

/// Seeding stop policy combining ratio, time, and other-seed count caps.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct SeedingLimitConfig {
    pub max_ratio: Option<f64>,
    pub max_seeding_seconds: Option<u64>,
    pub max_other_seeds: Option<u32>,
}

/// Which seeding limit caused a torrent to stop seeding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedingStopReason {
    Ratio,
    Time,
    SeedCount,
}

/// Normalizes `max_other_seeds` so `Some(0)` means unlimited (`None`) instead of instant stop.
pub(super) fn normalize_max_other_seeds(value: Option<u32>) -> Option<u32> {
    value.filter(|&cap| cap > 0)
}

/// Returns `true` when observed `other_seeds` meets or exceeds `max_other_seeds`.
pub fn should_stop_seeding_for_seed_cap(
    other_seeds: Option<u32>,
    max_other_seeds: Option<u32>,
) -> bool {
    matches!(
        (other_seeds, normalize_max_other_seeds(max_other_seeds)),
        (Some(seen), Some(cap)) if seen >= cap
    )
}

/// Evaluates whether any configured seeding limit (ratio, time, or other-seed count) is met.
pub fn seeding_limit_reached(
    report: &TorrentStatsReport,
    limits: &SeedingLimitConfig,
) -> Option<SeedingStopReason> {
    if let Some(max_ratio) = limits.max_ratio {
        if report.ratio >= max_ratio {
            return Some(SeedingStopReason::Ratio);
        }
    }
    if let Some(max_seconds) = limits.max_seeding_seconds {
        if report.seeding_seconds >= max_seconds {
            return Some(SeedingStopReason::Time);
        }
    }
    let cap = normalize_max_other_seeds(limits.max_other_seeds)
        .or_else(|| normalize_max_other_seeds(report.max_other_seeds));
    if should_stop_seeding_for_seed_cap(report.seed_count, cap) {
        return Some(SeedingStopReason::SeedCount);
    }
    None
}

#[derive(Debug, Clone)]
pub struct TorrentManagerConfig {
    pub default_save_dir: PathBuf,
    pub enable_dht: bool,
    pub dht_persistence_path: Option<PathBuf>,
    /// Defaults to .slipstream-torrents under the default save directory.
    pub state_dir: Option<PathBuf>,
    pub max_open_files: usize,
    /// `None` disables incoming TCP. Use `Some(0..1)` to choose an available port.
    pub listen_port_range: Option<Range<u16>>,
    pub enable_upnp: bool,
    pub global_download_limit_bps: Option<u64>,
    pub global_upload_limit_bps: Option<u64>,
    pub default_sequential: bool,
    pub enable_trackers: bool,
    pub socks_proxy_url: Option<String>,
    pub blocklist_url: Option<String>,
    /// Permit loopback tracker addresses for local tests.
    pub allow_loopback: bool,
    pub magnet_metadata_timeout: Duration,
    /// Optional global seed-count stop cap (`other_seeds >= max_other_seeds` pauses seeding).
    pub max_other_seeds: Option<u32>,
    /// BitTorrent MSE/PE transport preference.
    pub protocol_encryption: ProtocolEncryptionMode,
    /// Global filename exclusion glob patterns applied across magnet, `.torrent`, and watch-folder intake.
    pub excluded_file_patterns: ExcludedFilePatterns,
    /// Optional local unicast IP address to bind TCP listener, outgoing peer sockets,
    /// UDP/HTTP tracker sockets, and DHT socket (for VPN interface binding).
    pub bind_ip: Option<IpAddr>,
    /// Start the session in strict offline/VPN-blocked mode (no DHT, no UPnP, no listener,
    /// no UDP tracker socket, and outgoing connections rejected).
    pub offline_mode: bool,
}

impl Default for TorrentManagerConfig {
    fn default() -> Self {
        Self {
            default_save_dir: PathBuf::from("downloads"),
            enable_dht: true,
            dht_persistence_path: None,
            state_dir: None,
            max_open_files: 256,
            listen_port_range: Some(6881..6891),
            enable_upnp: false,
            global_download_limit_bps: None,
            global_upload_limit_bps: None,
            default_sequential: false,
            enable_trackers: true,
            socks_proxy_url: None,
            blocklist_url: None,
            allow_loopback: false,
            magnet_metadata_timeout: Duration::from_secs(120),
            max_other_seeds: None,
            protocol_encryption: ProtocolEncryptionMode::Enabled,
            excluded_file_patterns: ExcludedFilePatterns::default(),
            bind_ip: None,
            offline_mode: false,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentAddOptions {
    /// Alternate output folder, either relative to `default_save_dir` or an absolute local path.
    pub save_dir: Option<PathBuf>,
    pub selected_file_indices: Option<Vec<usize>>,
    pub file_priorities: HashMap<usize, FilePriority>,
    pub sequential: Option<bool>,
    /// Defaults to the effective sequential preference.
    pub first_and_last_pieces_first: Option<bool>,
    pub start_paused: bool,
    /// Allow opening and verifying files already present in the save directory.
    pub overwrite: bool,
    pub initial_peers: Vec<SocketAddr>,
    pub download_limit_bps: Option<u64>,
    pub upload_limit_bps: Option<u64>,
    pub max_other_seeds: Option<u32>,
    /// Additional filename exclusion glob patterns merged with global manager patterns.
    pub excluded_file_patterns: ExcludedFilePatterns,
}

pub struct TorrentManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    config: TorrentManagerConfig,
    session: Arc<Session>,
    lifecycle: AsyncRwLock<()>,
    shutting_down: AtomicBool,
    stop: CancellationToken,
    entries: RwLock<BTreeMap<String, Arc<Entry>>>,
    claims: claims::PathClaims,
    ownership: TorrentOwnershipStore,
    file_handles: Arc<FileHandleCache>,
    blocklist: Option<Arc<Blocklist>>,
    banned_ips: Arc<RwLock<HashSet<IpAddr>>>,
    global_max_other_seeds: RwLock<Option<u32>>,
    excluded_file_patterns: RwLock<ExcludedFilePatterns>,
}

struct Entry {
    id: String,
    source: String,
    magnet: Option<ParsedMagnet>,
    created_at: DateTime<Utc>,
    operation: AsyncMutex<()>,
    bitmap: SharedBitmap,
    files: PayloadFiles,
    path_overrides: SharedPathOverrides,
    state: Mutex<EntryState>,
}

struct EntryState {
    base_save_dir: PathBuf,
    save_dir: PathBuf,
    options: TorrentAddOptions,
    metadata: Option<Arc<TorrentMetadata>>,
    bytes: Option<Bytes>,
    handle: Option<Arc<ManagedTorrent>>,
    claims: Option<claims::Reservation>,
    resolution: Option<(CancellationToken, JoinHandle<()>)>,
    error: Option<String>,
    existing_file_conflicts: Option<Vec<PathBuf>>,
    bitmap_synced: bool,
    completed_at: Option<DateTime<Utc>>,
    reset_completion_after_recheck: bool,
    extra_trackers: Vec<String>,
    previous_uploads: u64,
    previous_seeding: Duration,
    saved_usage: persistence::Usage,
    access: Option<Arc<TorrentAccess>>,
    live_storage: Option<LiveStorageHandle>,
    seen_peers: u32,
    peer_rate_samples: HashMap<String, (u64, Instant)>,
    download_speed: SpeedSmoother,
    upload_speed: SpeedSmoother,
    updated_at: DateTime<Utc>,
}

impl TorrentManager {
    pub async fn new(mut config: TorrentManagerConfig) -> Result<Self, TorrentError> {
        if config.protocol_encryption == ProtocolEncryptionMode::Required {
            return Err(TorrentError::Unsupported(
                "MSE/PE protocol encryption handshake is not yet implemented in vendored librqbit; cannot enforce Required mode without plaintext fallback".into(),
            ));
        }
        config.default_save_dir = strip_verbatim_disk_prefix(&config.default_save_dir)?;
        validate_local_path(&config.default_save_dir)?;
        config.default_save_dir = std::path::absolute(&config.default_save_dir)?;
        validate_save_directory(&config.default_save_dir)?;
        config.max_other_seeds = normalize_max_other_seeds(config.max_other_seeds);
        if let Some(ip) = config.bind_ip {
            let canonical = ip.to_canonical();
            if canonical.is_unspecified() || canonical.is_multicast() {
                return Err(TorrentError::InvalidState(
                    "bind_ip must be a specific unicast IP address".into(),
                ));
            }
            config.bind_ip = Some(canonical);
        }
        config.dht_persistence_path = config
            .dht_persistence_path
            .take()
            .filter(|_| !config.offline_mode && config.enable_dht && config.bind_ip.is_none())
            .map(|path| prepare_dht_persistence(&path))
            .transpose()?;
        config.socks_proxy_url = validate_socks_proxy(config.socks_proxy_url.as_deref())?;
        let blocklist =
            crate::blocklist::load_local(config.blocklist_url.as_deref())?.map(Arc::new);
        let tracker_client = trackers::http_client_bound(
            config.allow_loopback,
            config.socks_proxy_url.as_deref(),
            config.bind_ip,
        )?;
        let state_dir = config
            .state_dir
            .clone()
            .unwrap_or_else(|| config.default_save_dir.join(".slipstream-torrents"));
        let state_dir = std::path::absolute(strip_verbatim_disk_prefix(&state_dir)?)?;
        let ownership = TorrentOwnershipStore::open(&state_dir)?;
        let persisted_bans = persistence::load_banned_ips(&ownership)?;
        let banned_ips: Arc<RwLock<HashSet<IpAddr>>> = Arc::new(RwLock::new(persisted_bans));
        let file_handles = FileHandleCache::new(config.max_open_files);
        let ratelimits = limits(
            config.global_download_limit_bps,
            config.global_upload_limit_bps,
        )?;
        let ephemeral = !config.offline_mode && config.listen_port_range.as_ref() == Some(&(0..1));
        if !config.offline_mode
            && !ephemeral
            && config
                .listen_port_range
                .as_ref()
                .is_some_and(|range| range.is_empty() || range.start == 0)
        {
            return Err(TorrentError::InvalidState(
                "invalid TCP listen range".into(),
            ));
        }
        let stop = CancellationToken::new();
        let session = {
            let mut attempts = if ephemeral { 5 } else { 1 };
            loop {
                let listen_port_range = if config.offline_mode {
                    None
                } else if ephemeral {
                    // v8 accepts a range, and reports 0 for a direct ephemeral bind.
                    let probe_ip = config.bind_ip.unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
                    let listener = tokio::net::TcpListener::bind((probe_ip, 0)).await?;
                    let port = listener.local_addr()?.port();
                    Some(port..port.saturating_add(1))
                } else {
                    config.listen_port_range.clone()
                };
                let attempt = stop.child_token();
                let cancel_attempt = attempt.clone().drop_guard();
                let (disable_dht_persistence, dht_config) = match &config.dht_persistence_path {
                    Some(path)
                        if !config.offline_mode
                            && config.enable_dht
                            && config.bind_ip.is_none() =>
                    {
                        (
                            false,
                            Some(librqbit::dht::PersistentDhtConfig {
                                config_filename: Some(path.clone()),
                                ..Default::default()
                            }),
                        )
                    }
                    _ => (true, None),
                };
                let start = Session::new_with_opts(
                    config.default_save_dir.clone(),
                    SessionOptions {
                        disable_dht: config.offline_mode || !config.enable_dht,
                        disable_dht_persistence,
                        dht_config,
                        listen_port_range,
                        enable_upnp_port_forwarding: !config.offline_mode
                            && config.bind_ip.is_none()
                            && config.enable_upnp,
                        socks_proxy_url: config.socks_proxy_url.clone(),
                        tracker_http_client: Some(tracker_client.clone()),
                        bind_ip: config.bind_ip,
                        offline_mode: config.offline_mode,
                        peer_ip_filter: Some(Arc::new({
                            let blocklist = blocklist.clone();
                            let banned_ips = banned_ips.clone();
                            move |ip| {
                                let canonical = ip.to_canonical();
                                blocklist
                                    .as_ref()
                                    .is_some_and(|list| list.contains(canonical))
                                    || banned_ips.read().unwrap().contains(&canonical)
                            }
                        })),
                        metadata_paths: Some(Arc::new(|bytes| {
                            let manifest =
                                crate::metadata::parse_wire_metadata(bytes, Path::new(""))?;
                            let paths = manifest
                                .file_specs
                                .into_iter()
                                .map(|file| PathBuf::from(file.relative_path))
                                .collect();
                            Ok((manifest.name, paths))
                        })),
                        ratelimits,
                        cancellation_token: Some(attempt),
                        ..Default::default()
                    },
                );
                let result = start.await;
                attempts -= 1;
                match result {
                    Ok(session) => {
                        cancel_attempt.disarm();
                        break session;
                    }
                    Err(error) if attempts == 0 => return Err(session_error(error)),
                    Err(_) => continue,
                }
            }
        };
        let global_max_other_seeds = RwLock::new(config.max_other_seeds);
        let excluded_file_patterns = RwLock::new(config.excluded_file_patterns.clone());
        let manager = Self {
            inner: Arc::new(ManagerInner {
                config,
                session,
                lifecycle: AsyncRwLock::new(()),
                shutting_down: AtomicBool::new(false),
                stop,
                entries: RwLock::new(BTreeMap::new()),
                claims: claims::PathClaims::default(),
                ownership,
                file_handles,
                blocklist,
                banned_ips,
                global_max_other_seeds,
                excluded_file_patterns,
            }),
        };
        manager.inner.restore_entries().await?;
        manager.inner.start_usage_checkpoints();
        Ok(manager)
    }

    /// Number of payload handles retained by this session.
    pub fn open_file_handle_count(&self) -> usize {
        self.inner.file_handles.len()
    }

    pub fn listen_port(&self) -> Option<u16> {
        self.inner.session.tcp_listen_port()
    }

    pub fn listen_addr(&self) -> Option<SocketAddr> {
        self.inner.session.tcp_listen_addr()
    }

    pub fn bind_ip(&self) -> Option<IpAddr> {
        self.inner.session.bind_ip()
    }

    pub fn is_offline(&self) -> bool {
        self.inner.session.is_offline()
    }

    pub fn dht_listen_addr(&self) -> Option<SocketAddr> {
        self.inner.session.dht_listen_addr()
    }

    pub fn udp_tracker_local_addr(&self) -> Option<SocketAddr> {
        self.inner.session.udp_tracker_local_addr()
    }

    pub fn inspect_torrent_bytes(
        &self,
        bytes: &[u8],
        save_dir: Option<&Path>,
    ) -> Result<TorrentMetadata, TorrentError> {
        parse_torrent_bytes_with_loopback(
            bytes,
            &self.inner.save_dir(save_dir)?,
            self.inner.config.allow_loopback,
        )
    }

    pub fn protocol_encryption_mode(&self) -> ProtocolEncryptionMode {
        self.inner.config.protocol_encryption
    }

    /// Returns whether genuine MSE/PE cryptographic peer handshakes are supported by the
    /// active peer transport.
    pub fn protocol_encryption_supported(&self) -> bool {
        false
    }

    pub fn inspect_magnet(&self, uri: &str) -> Result<ParsedMagnet, TorrentError> {
        parse_magnet_uri_with_loopback(uri, self.inner.config.allow_loopback)
    }

    pub fn excluded_file_patterns(&self) -> ExcludedFilePatterns {
        self.inner.excluded_file_patterns.read().unwrap().clone()
    }

    pub fn set_excluded_file_patterns(&self, patterns: ExcludedFilePatterns) {
        *self.inner.excluded_file_patterns.write().unwrap() = patterns;
    }

    /// Evaluates a resolved torrent's files against the effective exclusion patterns
    /// (global + per-torrent + optional `extra_patterns`) without mutating torrent state.
    pub fn evaluate_file_exclusions(
        &self,
        id: &str,
        extra_patterns: Option<&ExcludedFilePatterns>,
    ) -> Result<Vec<FileExclusionEvaluation>, TorrentError> {
        let entry = self.inner.entry(id)?;
        let state = entry.state.lock().unwrap();
        let metadata = state.metadata.as_ref().ok_or_else(unresolved)?;
        let mut effective = self
            .inner
            .effective_excluded_patterns(&state.options.excluded_file_patterns);
        if let Some(extra) = extra_patterns {
            effective = effective.merged_with(extra);
        }
        Ok(effective.evaluate_files(&metadata.files))
    }

    /// Re-evaluates a resolved torrent's files against the current effective
    /// [`ExcludedFilePatterns`], marking any matching files as unselected (`Skip`).
    /// Returns the sorted list of file indices excluded by pattern.
    pub async fn reapply_excluded_file_patterns(
        &self,
        id: &str,
    ) -> Result<Vec<usize>, TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let metadata = entry.metadata()?;
        let effective = {
            let state = entry.state.lock().unwrap();
            self.inner
                .effective_excluded_patterns(&state.options.excluded_file_patterns)
        };
        let mut excluded = Vec::new();
        for (index, spec) in metadata.file_specs.iter().enumerate() {
            if !spec.is_padding && effective.is_excluded(&spec.relative_path) {
                excluded.push(index);
            }
        }
        if excluded.is_empty() {
            return Ok(excluded);
        }
        let excluded_set: HashSet<usize> = excluded.iter().copied().collect();
        let (handle, bytes, current_selected, mut updated_priorities, previous_priorities) = {
            let state = entry.state.lock().unwrap();
            let current_selected: HashSet<usize> = metadata
                .files
                .iter()
                .filter(|file| state.is_selected(file))
                .map(|file| file.index)
                .collect();
            (
                state.handle.clone(),
                state.bytes.clone(),
                current_selected,
                state.options.file_priorities.clone(),
                state.options.file_priorities.clone(),
            )
        };
        let mut new_selected = current_selected.clone();
        for &index in &excluded_set {
            new_selected.remove(&index);
            updated_priorities.insert(index, FilePriority::Skip);
        }
        if new_selected.is_empty() {
            return Err(TorrentError::InvalidState(
                "cannot exclude all files in a torrent".into(),
            ));
        }
        if new_selected != current_selected || updated_priorities != previous_priorities {
            let previous_selected = entry
                .state
                .lock()
                .unwrap()
                .options
                .selected_file_indices
                .clone();
            let mut sorted_selected: Vec<usize> = new_selected.into_iter().collect();
            sorted_selected.sort_unstable();
            if let Some(handle) = handle {
                let bytes = bytes.ok_or_else(unresolved)?;
                check_selected_destinations(
                    &metadata,
                    Some(&sorted_selected),
                    false,
                    &entry.files,
                )?;
                self.inner
                    .detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                    .await?;
                {
                    let mut state = entry.state.lock().unwrap();
                    state.options.selected_file_indices = Some(sorted_selected);
                    state.options.file_priorities = updated_priorities;
                    state.updated_at = Utc::now();
                }
                if let Err(error) = self
                    .inner
                    .attach(&entry, bytes.clone(), metadata.clone(), true, None)
                    .await
                {
                    {
                        let mut state = entry.state.lock().unwrap();
                        state.options.selected_file_indices = previous_selected;
                        state.options.file_priorities = previous_priorities;
                    }
                    self.inner.reattach(&entry, bytes, metadata).await?;
                    return Err(error);
                }
            } else {
                let mut state = entry.state.lock().unwrap();
                state.options.selected_file_indices = Some(sorted_selected);
                state.options.file_priorities = updated_priorities;
                state.updated_at = Utc::now();
            }
            self.inner.persist_registration(&entry)?;
        }
        Ok(excluded)
    }

    pub async fn add_torrent(&self, req: AddTorrentRequest) -> Result<String, TorrentError> {
        self.add_torrent_with_options(req, TorrentAddOptions::default())
            .await
    }

    pub async fn add_torrent_with_options(
        &self,
        req: AddTorrentRequest,
        mut options: TorrentAddOptions,
    ) -> Result<String, TorrentError> {
        options.save_dir = req.save_dir.map(PathBuf::from).or(options.save_dir);
        options.selected_file_indices = req.selected_file_indices.or(options.selected_file_indices);
        options.sequential = Some(req.sequential);
        options.first_and_last_pieces_first = req
            .first_and_last_pieces_first
            .or(options.first_and_last_pieces_first);
        options.overwrite |= req.overwrite_existing;
        options.start_paused = req.start_paused;
        if is_magnet_source(&req.source) {
            let normalized = normalize_torrent_source(&req.source)?;
            return self.add_magnet(&normalized, options).await;
        }
        self.inner.check_running()?;
        let bytes = read_torrent_file(Path::new(&req.source)).await?;
        self.add_pre_resolved_torrent(req.source, bytes.into(), options)
            .await
    }

    pub async fn preview_source(
        &self,
        source: &str,
        save_dir: Option<&Path>,
        cancel: CancellationToken,
    ) -> Result<(TorrentPreviewResult, Option<Bytes>, Vec<SocketAddr>), TorrentError> {
        // A network lookup must not hold the lifecycle lock through shutdown.
        self.inner.check_running()?;
        let save_dir = self.inner.save_dir(save_dir)?;
        let (mut metadata, magnet, bytes, mut seen_peers) = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(TorrentError::InvalidState("preview canceled".into()));
            }
            () = self.inner.stop.cancelled() => {
                return Err(TorrentError::InvalidState("torrent manager is stopped".into()));
            }
            result = self.preview_metadata(source, &save_dir) => result?,
        };
        let info_hash = metadata
            .info_hash_v1
            .map(hex::encode)
            .ok_or_else(unsupported_v2)?;
        if let Some(magnet) = &magnet {
            validate_magnet_hashes(magnet, &metadata)?;
        }
        if metadata.private {
            seen_peers.clear();
        }
        let global_exclusions = self.excluded_file_patterns();
        global_exclusions.apply_to_file_entries(&mut metadata.files);
        let trackers = magnet.as_ref().map_or_else(
            || torrent_trackers(Some(&metadata), None, &[]),
            |magnet| magnet.trackers.clone(),
        );
        let name = metadata
            .name
            .or_else(|| magnet.as_ref().map(ParsedMagnet::safe_display_name))
            .unwrap_or_else(|| info_hash.clone());
        let seen_peer_count = u32::try_from(seen_peers.len()).unwrap_or(u32::MAX);
        Ok((
            TorrentPreviewResult {
                info_hash,
                name,
                version: telemetry::version_label(metadata.version).into(),
                total_bytes: metadata.total_bytes,
                piece_length: metadata.piece_length,
                total_pieces: metadata.total_pieces,
                private: metadata.private,
                trackers,
                files: metadata.files,
                seen_peers: seen_peer_count,
                is_magnet: magnet.is_some(),
                preview_token: None,
            },
            Some(bytes),
            seen_peers,
        ))
    }

    async fn preview_metadata(
        &self,
        source: &str,
        save_dir: &Path,
    ) -> Result<
        (
            TorrentMetadata,
            Option<ParsedMagnet>,
            Bytes,
            Vec<SocketAddr>,
        ),
        TorrentError,
    > {
        if !is_magnet_source(source) {
            let bytes = read_torrent_file(Path::new(source)).await?;
            let metadata = parse_torrent_bytes(&bytes, save_dir)?;
            return Ok((metadata, None, bytes.into(), Vec::new()));
        }

        let magnet = self.inspect_magnet(source)?;
        if magnet.info_hash_v1_hex.is_none() {
            return Err(unsupported_v2());
        }
        if self.inner.config.offline_mode {
            return Err(TorrentError::InvalidState(
                "torrent manager is in offline mode".into(),
            ));
        }
        let deadline = time::Instant::now() + self.inner.config.magnet_metadata_timeout;
        // librqbit's internal HTTP client follows redirects and buffers the entire tracker
        // response. Automatic previews use only validated UDP endpoints, peer hints, and DHT.
        let trackers = time::timeout_at(deadline, self.inner.magnet_trackers(&magnet, &[], true))
            .await
            .map_err(|_| TorrentError::Session("magnet metadata resolution timed out".into()))?;
        let mut initial_peers = Vec::new();
        self.inner
            .merge_peer_hints(&mut initial_peers, &magnet.peer_hints);
        let uri = magnet.v1_uri(&trackers).ok_or_else(unsupported_v2)?;
        if !self.inner.config.enable_dht && trackers.is_empty() && initial_peers.is_empty() {
            let reason = if self.inner.config.enable_trackers {
                "Preview needs DHT or a reachable UDP tracker (or x.pe peer hints). Choose Download to start with the magnet's HTTP trackers."
            } else {
                "DHT and trackers are disabled for magnet preview"
            };
            return Err(TorrentError::InvalidState(reason.into()));
        }
        let resolve = self.inner.session.add_torrent(
            AddTorrent::from_url(uri),
            Some(AddTorrentOptions {
                list_only: true,
                initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
                output_folder: Some(save_dir.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        );
        let response = time::timeout_at(deadline, resolve)
            .await
            .map_err(resolution_timeout)?
            .map_err(session_error)?;
        let resolved = resolved_magnet(response)?;
        let metadata = crate::metadata::parse_wire_metadata(&resolved.torrent_bytes, save_dir)?;
        Ok((
            metadata,
            Some(magnet),
            resolved.torrent_bytes,
            resolved.seen_peers,
        ))
    }

    pub async fn add_torrent_bytes(
        &self,
        bytes: &[u8],
        options: TorrentAddOptions,
    ) -> Result<String, TorrentError> {
        self.add_pre_resolved_torrent(String::new(), Bytes::copy_from_slice(bytes), options)
            .await
    }

    pub async fn add_pre_resolved_torrent(
        &self,
        source: String,
        bytes: Bytes,
        mut options: TorrentAddOptions,
    ) -> Result<String, TorrentError> {
        let _running = self.inner.running().await?;
        let save_dir = self.inner.save_dir(options.save_dir.as_deref())?;
        let (source, mut metadata, magnet) = if is_magnet_source(&source) {
            let normalized_source = normalize_torrent_source(&source)?;
            let magnet = self.inspect_magnet(&normalized_source)?;
            let mut metadata = parse_wire_metadata_with_loopback(
                &bytes,
                &save_dir,
                self.inner.config.allow_loopback,
            )?;
            validate_magnet_hashes(&magnet, &metadata)?;
            if self.inner.config.enable_trackers {
                // Restore vetted magnet trackers for the explicit download after a UDP/DHT preview.
                let trackers = self.inner.magnet_trackers(&magnet, &[], false).await;
                metadata.announce = None;
                metadata.announce_list.clear();
                merge_metadata_trackers(&mut metadata, &trackers);
            }
            if options.selected_file_indices.is_none() {
                options
                    .selected_file_indices
                    .clone_from(&magnet.select_only);
            }
            if !metadata.private {
                self.inner
                    .merge_peer_hints(&mut options.initial_peers, &magnet.peer_hints);
            }
            (normalized_source, metadata, Some(magnet))
        } else {
            (
                source,
                parse_torrent_bytes_with_loopback(
                    &bytes,
                    &save_dir,
                    self.inner.config.allow_loopback,
                )?,
                None,
            )
        };
        if options.selected_file_indices.is_none() {
            let effective_exclusions = self
                .inner
                .effective_excluded_patterns(&options.excluded_file_patterns);
            apply_excluded_patterns_to_options(&metadata, &effective_exclusions, &mut options);
        }
        normalize_initial_priorities(&metadata, &mut options)?;
        let effective_save_dir = effective_torrent_dir(&save_dir, &metadata)?;
        if effective_save_dir != save_dir {
            reresolve_metadata_paths(&mut metadata, &effective_save_dir)?;
        }
        let id = metadata
            .info_hash_v1
            .map(hex::encode)
            .ok_or_else(unsupported_v2)?;
        let entry = Arc::new(Entry::new(
            id.clone(),
            source,
            save_dir,
            effective_save_dir,
            magnet,
            options,
            self.inner.ownership.load(&id)?,
        ));
        let _operation = entry.operation.lock().await;
        self.inner.insert(&entry)?;
        if let Err(error) = self
            .inner
            .attach(&entry, bytes, Arc::new(metadata), false, None)
            .await
        {
            self.inner.entries.write().unwrap().remove(&id);
            return Err(error);
        }
        if let Err(error) = self.inner.persist_registration(&entry) {
            let handle = entry.state.lock().unwrap().handle.clone();
            if let Some(handle) = handle {
                let _ = handle.wait_until_initialized().await;
                let _ = self
                    .inner
                    .detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                    .await;
            }
            self.inner.entries.write().unwrap().remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    pub async fn add_magnet(
        &self,
        uri: &str,
        mut options: TorrentAddOptions,
    ) -> Result<String, TorrentError> {
        let _running = self.inner.running().await?;
        let normalized = normalize_torrent_source(uri)?;
        let magnet = self.inspect_magnet(&normalized)?;
        let id = magnet.info_hash_v1_hex.clone().ok_or_else(unsupported_v2)?;
        let save_dir = self.inner.save_dir(options.save_dir.as_deref())?;
        limits(options.download_limit_bps, options.upload_limit_bps)?;
        if options.selected_file_indices.is_none() {
            options
                .selected_file_indices
                .clone_from(&magnet.select_only);
        }
        self.inner
            .merge_peer_hints(&mut options.initial_peers, &magnet.peer_hints);
        let entry = Arc::new(Entry::new(
            id.clone(),
            normalized,
            save_dir.clone(),
            save_dir,
            Some(magnet),
            options,
            self.inner.ownership.load(&id)?,
        ));
        let _operation = entry.operation.lock().await;
        self.inner.insert(&entry)?;
        if let Err(error) = self.inner.persist_registration(&entry) {
            self.inner.entries.write().unwrap().remove(&id);
            return Err(error);
        }
        self.inner.start_resolution(&entry);
        Ok(id)
    }

    pub fn list_files(&self, id: &str) -> Result<Vec<TorrentFileEntry>, TorrentError> {
        self.inner.entry(id)?.list_files()
    }

    pub fn list_file_snapshots(&self, id: &str) -> Result<Vec<TorrentFileSnapshot>, TorrentError> {
        self.inner.entry(id)?.list_file_snapshots(&self.inner)
    }

    pub async fn set_file_priorities(
        &self,
        id: &str,
        priorities: HashMap<usize, FilePriority>,
    ) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let metadata = entry.metadata()?;
        for &index in priorities.keys() {
            validate_selection(&metadata, &[index])?;
        }
        if priorities.is_empty() {
            return Ok(());
        }

        let (handle, bytes, current_selected, mut updated_priorities, previous_priorities) = {
            let state = entry.state.lock().unwrap();
            let current_selected: HashSet<usize> = metadata
                .files
                .iter()
                .filter(|file| state.is_selected(file))
                .map(|file| file.index)
                .collect();
            (
                state.handle.clone(),
                state.bytes.clone(),
                current_selected,
                state.options.file_priorities.clone(),
                state.options.file_priorities.clone(),
            )
        };

        let mut new_selected = current_selected.clone();
        for (index, priority) in priorities {
            if priority == FilePriority::Skip {
                new_selected.remove(&index);
                updated_priorities.insert(index, FilePriority::Skip);
            } else {
                new_selected.insert(index);
                if priority == FilePriority::Normal {
                    updated_priorities.remove(&index);
                } else {
                    updated_priorities.insert(index, priority);
                }
            }
        }

        if new_selected.is_empty() {
            return Err(TorrentError::InvalidState(
                "at least one file must be selected".into(),
            ));
        }

        if new_selected != current_selected {
            let previous_selected = entry
                .state
                .lock()
                .unwrap()
                .options
                .selected_file_indices
                .clone();
            let mut sorted_selected: Vec<usize> = new_selected.into_iter().collect();
            sorted_selected.sort_unstable();
            if let Some(handle) = handle {
                let bytes = bytes.ok_or_else(unresolved)?;
                check_selected_destinations(
                    &metadata,
                    Some(&sorted_selected),
                    false,
                    &entry.files,
                )?;
                self.inner
                    .detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                    .await?;
                {
                    let mut state = entry.state.lock().unwrap();
                    state.options.selected_file_indices = Some(sorted_selected);
                    state.options.file_priorities = updated_priorities;
                    state.updated_at = Utc::now();
                }
                if let Err(error) = self
                    .inner
                    .attach(&entry, bytes.clone(), metadata.clone(), true, None)
                    .await
                {
                    {
                        let mut state = entry.state.lock().unwrap();
                        state.options.selected_file_indices = previous_selected;
                        state.options.file_priorities = previous_priorities;
                    }
                    self.inner.reattach(&entry, bytes, metadata).await?;
                    return Err(error);
                }
            } else {
                let mut state = entry.state.lock().unwrap();
                state.options.selected_file_indices = Some(sorted_selected);
                state.options.file_priorities = updated_priorities;
                state.updated_at = Utc::now();
            }
        } else {
            let priority_order = {
                let mut state = entry.state.lock().unwrap();
                state.options.file_priorities = updated_priorities;
                state.updated_at = Utc::now();
                compute_file_priority_order(&metadata, &state.options)
            };
            if let Some(handle) = handle {
                handle.set_file_priority_order(priority_order);
            }
        }

        self.inner.persist_registration(&entry)
    }

    pub async fn set_folder_priority(
        &self,
        id: &str,
        folder_prefix: &str,
        priority: FilePriority,
    ) -> Result<(), TorrentError> {
        let normalized = validate_relative_path(folder_prefix)?;
        let prefix_with_slash = format!("{normalized}/");
        let metadata = self.inner.entry(id)?.metadata()?;
        let mut updates = HashMap::new();
        for (index, spec) in metadata.file_specs.iter().enumerate() {
            if spec.is_padding {
                continue;
            }
            if spec.relative_path == normalized
                || spec.relative_path.starts_with(&prefix_with_slash)
            {
                updates.insert(index, priority);
            }
        }
        if updates.is_empty() {
            return Err(TorrentError::NotFound(format!(
                "torrent folder or file path: {normalized}"
            )));
        }
        self.set_file_priorities(id, updates).await
    }

    pub async fn rename_torrent_entry(
        &self,
        id: &str,
        old_relative_path: &str,
        new_relative_path: &str,
    ) -> Result<(), TorrentError> {
        let old_rel = validate_relative_path(old_relative_path)?;
        let new_rel = validate_relative_path(new_relative_path)?;
        if old_rel == new_rel {
            return Ok(());
        }

        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;

        let (base_save_dir, save_dir, metadata, access, live_storage) = {
            let state = entry.state.lock().unwrap();
            (
                state.base_save_dir.clone(),
                state.save_dir.clone(),
                state.metadata.clone().ok_or_else(unresolved)?,
                state.access.clone(),
                state.live_storage.clone(),
            )
        };

        let old_prefix = format!("{old_rel}/");
        let mut proposed_specs = metadata.file_specs.clone();
        let mut plan = Vec::new();

        for (index, spec) in proposed_specs.iter_mut().enumerate() {
            if spec.is_padding {
                continue;
            }
            let updated_rel = if spec.relative_path == old_rel {
                Some(new_rel.clone())
            } else if let Some(rest) = spec.relative_path.strip_prefix(&old_prefix) {
                Some(validate_relative_path(&format!("{new_rel}/{rest}"))?)
            } else {
                None
            };
            if let Some(updated_rel) = updated_rel {
                let dst = safe_join_under(&save_dir, &updated_rel)?;
                validate_output(&save_dir, &dst)?;
                plan.push(relocation::RenamePlanItem {
                    file_index: index,
                    old_relative: spec.relative_path.clone(),
                    new_relative: updated_rel.clone(),
                    src: metadata.resolved_paths[index].clone(),
                    dst,
                });
                spec.relative_path = updated_rel;
            }
        }

        if plan.is_empty() {
            return Err(TorrentError::NotFound(format!(
                "torrent entry not found: {old_rel}"
            )));
        }

        // Validate full proposed layout for case-insensitive duplicates and file-vs-dir collisions.
        validate_proposed_layout(&proposed_specs)?;
        let proposed_resolved_paths: Vec<PathBuf> = proposed_specs
            .iter()
            .map(|spec| safe_join_under(&save_dir, &spec.relative_path).map_err(TorrentError::from))
            .collect::<Result<_, _>>()?;
        for item in &plan {
            validate_output(&save_dir, &item.src)?;
            validate_output(&save_dir, &item.dst)?;
        }

        let mut proposed_metadata = (*metadata).clone();
        proposed_metadata.file_specs = proposed_specs;
        for (file, spec) in proposed_metadata
            .files
            .iter_mut()
            .zip(&proposed_metadata.file_specs)
        {
            file.relative_path = spec.relative_path.clone();
        }
        proposed_metadata.resolved_paths = proposed_resolved_paths;

        // Reserve new path claims before touching disk.
        let new_claims = self.inner.reserve_paths(
            &entry,
            &proposed_metadata,
            &proposed_metadata.resolved_paths,
        )?;

        // Suspend torrent file I/O, evict cached handles from the LRU manager, perform disk
        // renames, AND update live PayloadStorage paths while holding `_rename_guard` so waiting
        // reader/writer threads can never open a stale pre-rename path.
        let rename_result = tokio::task::spawn_blocking({
            let save_dir = save_dir.clone();
            let base_save_dir = base_save_dir.clone();
            let files = entry.files.clone();
            let access = access.clone();
            let live_storage = live_storage.clone();
            move || {
                let _rename_guard = access.as_ref().map(|access| access.begin_rename());
                match relocation::rename_entries(&save_dir, &base_save_dir, &plan, &files) {
                    Ok(updated_identities) => {
                        if let Some(live_storage) = &live_storage {
                            for (index, new_path, new_identity) in updated_identities {
                                live_storage.update_file_path(index, new_path, new_identity);
                            }
                        }
                        Ok(())
                    }
                    Err(failure) => {
                        if let Some(live_storage) = &live_storage {
                            for item in &failure.unreverted {
                                live_storage.update_file_path(
                                    item.file_index,
                                    item.dst.clone(),
                                    item.identity,
                                );
                            }
                        }
                        Err(failure)
                    }
                }
            }
        })
        .await
        .map_err(|error| TorrentError::Session(format!("torrent rename task failed: {error}")))?;

        if let Err(mut failure) = rename_result {
            if !failure.unreverted.is_empty() {
                let mut reconciled = (*metadata).clone();
                {
                    let mut overrides = entry.path_overrides.write().unwrap();
                    for item in &failure.unreverted {
                        if let Some(spec) = reconciled.file_specs.get_mut(item.file_index) {
                            spec.relative_path = item.new_relative.clone();
                        }
                        if let Some(file) = reconciled.files.get_mut(item.file_index) {
                            file.relative_path = item.new_relative.clone();
                        }
                        if let Some(path) = reconciled.resolved_paths.get_mut(item.file_index) {
                            *path = item.dst.clone();
                        }
                        overrides.insert(item.file_index, item.new_relative.clone());
                    }
                }
                let reconciled_claims =
                    self.inner
                        .reserve_paths(&entry, &reconciled, &reconciled.resolved_paths);
                {
                    let mut state = entry.state.lock().unwrap();
                    state.metadata = Some(Arc::new(reconciled));
                    if let Ok(claims) = reconciled_claims {
                        state.claims = Some(claims);
                    }
                    state.updated_at = Utc::now();
                }
                if let Err(persist_err) = self.inner.persist_registration(&entry) {
                    failure.error = TorrentError::Session(format!(
                        "{}. Failed to persist reconciled paths: {persist_err}",
                        failure.error
                    ));
                }
            }
            drop(new_claims);
            return Err(failure.error);
        }

        {
            let mut overrides = entry.path_overrides.write().unwrap();
            for (index, spec) in proposed_metadata.file_specs.iter().enumerate() {
                if !spec.is_padding {
                    overrides.insert(index, spec.relative_path.clone());
                }
            }
        }
        {
            let mut state = entry.state.lock().unwrap();
            state.metadata = Some(Arc::new(proposed_metadata));
            state.claims = Some(new_claims);
            state.updated_at = Utc::now();
        }

        self.inner.persist_registration(&entry)
    }

    pub async fn add_peer(&self, id: &str, addr: &str) -> Result<SocketAddr, TorrentError> {
        let _running = self.inner.running().await?;
        let socket_addr = parse_peer_addr(addr, self.inner.config.allow_loopback)?;
        if self.inner.is_ip_blocked(socket_addr.ip()) {
            return Err(TorrentError::InvalidState(format!(
                "peer IP is blocked or banned: {}",
                socket_addr.ip()
            )));
        }
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let handle = {
            let mut state = entry.state.lock().unwrap();
            if !state.options.initial_peers.contains(&socket_addr) {
                state.options.initial_peers.push(socket_addr);
            }
            state.updated_at = Utc::now();
            state.handle.clone()
        };
        if let Some(handle) = handle {
            handle.add_peer(socket_addr).map_err(session_error)?;
        }
        Ok(socket_addr)
    }

    pub async fn ban_peer(&self, ip: IpAddr) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let canonical = ip.to_canonical();
        let inserted = self.inner.banned_ips.write().unwrap().insert(canonical);
        if inserted {
            self.inner.persist_banned_ips()?;
        }
        for entry in self.inner.list_entries() {
            let handle = {
                let mut state = entry.state.lock().unwrap();
                state
                    .options
                    .initial_peers
                    .retain(|peer| peer.ip().to_canonical() != canonical);
                state.handle.clone()
            };
            if let Some(handle) = handle {
                let _ = handle.disconnect_peer_ip(canonical);
            }
        }
        Ok(())
    }

    pub fn unban_peer(&self, ip: IpAddr) -> Result<bool, TorrentError> {
        self.inner.check_running()?;
        let canonical = ip.to_canonical();
        let removed = self.inner.banned_ips.write().unwrap().remove(&canonical);
        if removed {
            self.inner.persist_banned_ips()?;
        }
        Ok(removed)
    }

    pub fn is_peer_banned(&self, ip: IpAddr) -> bool {
        let canonical = ip.to_canonical();
        self.inner.banned_ips.read().unwrap().contains(&canonical)
    }

    pub fn banned_peers(&self) -> Vec<IpAddr> {
        let mut peers: Vec<IpAddr> = self
            .inner
            .banned_ips
            .read()
            .unwrap()
            .iter()
            .copied()
            .collect();
        peers.sort_unstable();
        peers
    }

    pub async fn set_max_other_seeds(
        &self,
        id: &str,
        max_other_seeds: Option<u32>,
    ) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let max_other_seeds = normalize_max_other_seeds(max_other_seeds);
        {
            let mut state = entry.state.lock().unwrap();
            state.options.max_other_seeds = max_other_seeds;
            state.updated_at = Utc::now();
        }
        let report = entry.report(&self.inner);
        if report.snapshot.status == slipstream_protocol::TransferStatus::Seeding
            && should_stop_seeding_for_seed_cap(report.seed_count, report.max_other_seeds)
        {
            self.inner.pause_entry(&entry).await?;
        }
        self.inner.persist_registration(&entry)
    }

    pub fn set_global_max_other_seeds(&self, max_other_seeds: Option<u32>) {
        *self.inner.global_max_other_seeds.write().unwrap() =
            normalize_max_other_seeds(max_other_seeds);
    }

    pub fn web_seeds(&self, id: &str) -> Result<Vec<String>, TorrentError> {
        Ok(self.inner.entry(id)?.metadata()?.web_seeds.clone())
    }

    pub fn export_torrent_bytes(&self, id: &str) -> Result<Vec<u8>, TorrentError> {
        let entry = self.inner.entry(id)?;
        let state = entry.state.lock().unwrap();
        let bytes = state.bytes.as_ref().ok_or_else(unresolved)?;
        let metadata = state.metadata.as_ref().ok_or_else(unresolved)?;
        let (announce, tiers) =
            export_tracker_tiers(metadata, entry.magnet.as_ref(), &state.extra_trackers);
        let exported = export_manifest(
            bytes,
            (!tiers.is_empty() || announce.is_some())
                .then_some((announce.as_ref(), tiers.as_slice())),
            &metadata.web_seeds,
            metadata.comment.as_deref(),
            metadata.created_by.as_deref(),
        )?;
        Ok(exported)
    }

    pub async fn set_file_selected(
        &self,
        id: &str,
        file_index: usize,
        selected: bool,
    ) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let files = entry.list_files()?;
        let mut indices: HashSet<_> = files
            .into_iter()
            .filter(|file| file.selected)
            .map(|file| file.index)
            .collect();
        let metadata = entry.metadata()?;
        validate_selection(&metadata, &[file_index])?;
        if selected {
            indices.insert(file_index);
        } else {
            indices.remove(&file_index);
        }
        self.inner.update_selection(&entry, indices).await
    }

    pub async fn set_selected_files(
        &self,
        id: &str,
        indices: &[usize],
    ) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let metadata = entry.metadata()?;
        validate_selection(&metadata, indices)?;
        self.inner
            .update_selection(&entry, indices.iter().copied().collect())
            .await
    }

    pub async fn pause(&self, id: &str) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        // Signal cancellation immediately so in-flight metadata resolution aborts
        // without blocking acquisition of `entry.operation`.
        entry.request_cancel_resolution();
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        self.inner.pause_entry(&entry).await?;
        self.inner.persist_registration(&entry)
    }

    /// Reliably stops a torrent in any state (`ResolvingMetadata`, `Initializing`,
    /// `Active`, `Seeding`, or `Paused`), cancelling in-flight metadata/init tasks,
    /// detaching the live session handle, releasing file handles, and transitioning
    /// the entry to `Paused` so it can be cleanly resumed later.
    pub async fn stop(&self, id: &str) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        entry.request_cancel_resolution();
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        self.inner.stop_entry(&entry).await?;
        self.inner.persist_registration(&entry)
    }

    pub async fn resume(&self, id: &str) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let handle = entry.state.lock().unwrap().handle.clone();
        if let Some(handle) = handle {
            let failed =
                handle.with_state(|state| matches!(state, librqbit::ManagedTorrentState::Error(_)));
            if failed {
                let mut state = entry.state.lock().unwrap();
                state.bitmap_synced = false;
                entry.bitmap.write().unwrap().set_bits(&[]);
            } else if handle.is_paused() {
                handle
                    .wait_until_initialized()
                    .await
                    .map_err(session_error)?;
            }
            let (metadata, indices, access) = {
                let state = entry.state.lock().unwrap();
                (
                    state.metadata.clone(),
                    state.options.selected_file_indices.clone(),
                    state.access.clone(),
                )
            };
            if failed || handle.is_paused() {
                if let Some(metadata) = metadata {
                    check_selected_destinations(
                        &metadata,
                        indices.as_deref(),
                        false,
                        &entry.files,
                    )?;
                }
                if failed {
                    if let Some(access) = &access {
                        access.set_read_only(false);
                    }
                }
                self.inner
                    .session
                    .unpause(&handle)
                    .await
                    .map_err(session_error)?;
            }
            if let Some(access) = access {
                access.set_paused(false);
            }
            entry.state.lock().unwrap().options.start_paused = false;
        } else {
            {
                let mut state = entry.state.lock().unwrap();
                state.options.start_paused = false;
                if state
                    .resolution
                    .as_ref()
                    .is_some_and(|(_, task)| !task.is_finished())
                    && state.error.is_none()
                {
                    return Ok(());
                }
            }
            let retry = {
                let state = entry.state.lock().unwrap();
                state.bytes.clone().zip(state.metadata.clone())
            };
            if let Some((bytes, metadata)) = retry {
                self.inner.reattach(&entry, bytes, metadata).await?;
            } else {
                self.inner.start_resolution(&entry);
            }
        }
        entry.state.lock().unwrap().updated_at = Utc::now();
        self.inner.persist_registration(&entry)
    }

    pub async fn force_recheck(&self, id: &str) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        entry.cancel_resolution().await;
        let handle = entry.state.lock().unwrap().handle.clone();
        if let Some(handle) = handle {
            self.inner
                .detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                .await?;
        }
        let manifest = {
            let mut state = entry.state.lock().unwrap();
            state.bitmap_synced = false;
            entry.bitmap.write().unwrap().set_bits(&[]);
            state.error = None;
            state.existing_file_conflicts = None;
            state.reset_completion_after_recheck = true;
            state.updated_at = Utc::now();
            state.bytes.clone().zip(state.metadata.clone())
        };
        if let Some((bytes, metadata)) = manifest {
            self.inner.reattach(&entry, bytes, metadata).await?;
        } else {
            self.inner.start_resolution(&entry);
        }
        Ok(())
    }

    pub async fn add_trackers(&self, id: &str, urls: Vec<String>) -> Result<(), TorrentError> {
        let urls = validated_tracker_urls(&urls, self.inner.config.allow_loopback)?;
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let (handle, new_trackers) = {
            let state = entry.state.lock().unwrap();
            let existing = tracker_urls(
                state.metadata.as_deref(),
                entry.magnet.as_ref(),
                &state.extra_trackers,
            )
            .collect::<HashSet<_>>();
            let new_trackers: Vec<_> = urls
                .into_iter()
                .filter(|url| !existing.contains(url))
                .collect();
            (state.handle.clone(), new_trackers)
        };
        if new_trackers.is_empty() {
            return Ok(());
        }
        if let Some(handle) = &handle {
            self.inner
                .detach(&entry, handle, time::Instant::now() + RATE_LIMIT_WAIT)
                .await?;
        }
        let manifest = {
            let mut state = entry.state.lock().unwrap();
            if let Some(metadata) = &mut state.metadata {
                merge_metadata_trackers(Arc::make_mut(metadata), &new_trackers);
            }
            state.extra_trackers.extend(new_trackers);
            state.updated_at = Utc::now();
            state.bytes.clone().zip(state.metadata.clone())
        };
        if let Some((bytes, metadata)) = manifest {
            if handle.is_some() {
                self.inner.reattach(&entry, bytes, metadata).await?;
            }
        } else {
            entry.cancel_resolution().await;
            self.inner.start_resolution(&entry);
        }
        self.inner.persist_registration(&entry)
    }

    pub async fn reannounce(&self, id: &str) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        let attached = {
            let state = entry.state.lock().unwrap();
            if state.options.start_paused {
                return Ok(());
            }
            state
                .handle
                .clone()
                .zip(state.bytes.clone().zip(state.metadata.clone()))
        };
        if let Some((handle, (bytes, metadata))) = attached {
            self.inner
                .detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                .await?;
            self.inner.reattach(&entry, bytes, metadata).await?;
        }
        Ok(())
    }

    pub async fn move_storage(&self, id: &str, new_save_dir: &Path) -> Result<(), TorrentError> {
        let inner = self.inner.clone();
        let id = id.to_owned();
        let new_save_dir = new_save_dir.to_owned();
        // Keep the operation lock through the filesystem transaction even if the caller cancels.
        tokio::spawn(async move { inner.move_storage(&id, &new_save_dir).await })
            .await
            .map_err(|error| TorrentError::Session(format!("storage move task failed: {error}")))?
    }

    /// Returns existing paths that were preserved by the ownership or selection check.
    pub async fn remove(&self, id: &str, delete_files: bool) -> Result<Vec<PathBuf>, TorrentError> {
        self.remove_with_deleter(id, delete_files, None::<fn(&Path) -> std::io::Result<()>>)
            .await
    }

    /// Remove a torrent and, when `delete_files` is true, delete only SlipStream-owned
    /// payload files. When `custom_deleter` is `Some`, each verified owned file path is
    /// passed to `custom_deleter` (for example, to move it to the OS Recycle Bin) instead
    /// of permanently unlinking it. Empty directories created by SlipStream are cleaned up
    /// identically in both modes.
    pub async fn remove_with_deleter<F>(
        &self,
        id: &str,
        delete_files: bool,
        mut custom_deleter: Option<F>,
    ) -> Result<Vec<PathBuf>, TorrentError>
    where
        F: FnMut(&Path) -> std::io::Result<()> + Send + 'static,
    {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        entry.request_cancel_resolution();
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        entry.cancel_resolution().await;
        let handle = entry.state.lock().unwrap().handle.clone();
        if let Some(handle) = handle {
            self.inner.detach_immediately(&entry, &handle).await?;
        }
        let mut skipped = Vec::new();
        if delete_files {
            let cleanup_args = {
                let state = entry.state.lock().unwrap();
                state.metadata.as_ref().map(|metadata| {
                    (
                        state.base_save_dir.clone(),
                        metadata.clone(),
                        entry.files.clone(),
                    )
                })
            };
            if let Some((base_save_dir, metadata, files)) = cleanup_args {
                skipped = tokio::task::spawn_blocking(move || {
                    cleanup_deleted_files(
                        &base_save_dir,
                        &metadata,
                        &files,
                        custom_deleter
                            .as_mut()
                            .map(|f| f as &mut dyn FnMut(&Path) -> std::io::Result<()>),
                    )
                })
                .await
                .map_err(|error| {
                    TorrentError::Session(format!("torrent file cleanup task failed: {error}"))
                })??;
            }
        }
        self.inner.unregister(id)?;
        self.inner.entries.write().unwrap().remove(id);
        Ok(skipped)
    }

    pub fn set_global_rate_limits(
        &self,
        down_bps: Option<u64>,
        up_bps: Option<u64>,
    ) -> Result<(), TorrentError> {
        self.inner.check_running()?;
        let rates = limits(down_bps, up_bps)?;
        self.inner
            .session
            .ratelimits
            .set_download_bps(rates.download_bps);
        self.inner
            .session
            .ratelimits
            .set_upload_bps(rates.upload_bps);
        Ok(())
    }

    /// Re-registers an initialized torrent so its new per-torrent limits apply to peer traffic.
    /// librqbit v8 takes per-torrent limits at registration. The recheck reuses existing files.
    pub async fn set_torrent_rate_limits(
        &self,
        id: &str,
        down_bps: Option<u64>,
        up_bps: Option<u64>,
    ) -> Result<(), TorrentError> {
        self.update_torrent_rate_limits(id, Some(down_bps), Some(up_bps))
            .await
    }

    pub async fn set_torrent_download_limit(
        &self,
        id: &str,
        down_bps: Option<u64>,
    ) -> Result<(), TorrentError> {
        self.update_torrent_rate_limits(id, Some(down_bps), None)
            .await
    }

    pub async fn set_torrent_upload_limit(
        &self,
        id: &str,
        up_bps: Option<u64>,
    ) -> Result<(), TorrentError> {
        self.update_torrent_rate_limits(id, None, Some(up_bps))
            .await
    }

    pub fn torrent_upload_limit(&self, id: &str) -> Result<Option<u64>, TorrentError> {
        let entry = self.inner.entry(id)?;
        let limit = entry.state.lock().unwrap().options.upload_limit_bps;
        Ok(limit)
    }

    async fn update_torrent_rate_limits(
        &self,
        id: &str,
        down_bps: Option<Option<u64>>,
        up_bps: Option<Option<u64>>,
    ) -> Result<(), TorrentError> {
        limits(down_bps.flatten(), up_bps.flatten())?;
        let deadline = time::Instant::now() + RATE_LIMIT_WAIT;
        let busy = |_| TorrentError::InvalidState("torrent is busy; try again shortly".into());
        let _running = time::timeout_at(deadline, self.inner.running())
            .await
            .map_err(busy)??;
        let entry = self.inner.entry(id)?;
        let _operation = time::timeout_at(deadline, entry.operation.lock())
            .await
            .map_err(busy)?;
        self.inner.check_entry(&entry)?;
        let (handle, manifest, previous, rates) = {
            let state = entry.state.lock().unwrap();
            let previous = limits(
                state.options.download_limit_bps,
                state.options.upload_limit_bps,
            )?;
            (
                state.handle.clone(),
                state.bytes.clone().zip(state.metadata.clone()),
                previous,
                limits(
                    down_bps.unwrap_or(state.options.download_limit_bps),
                    up_bps.unwrap_or(state.options.upload_limit_bps),
                )?,
            )
        };
        if rates == previous {
            return Ok(());
        }
        if let Some(handle) = &handle {
            self.inner.detach(&entry, handle, deadline).await?;
        }
        {
            let mut state = entry.state.lock().unwrap();
            state.options.download_limit_bps = rates.download_bps.map(|rate| u64::from(rate.get()));
            state.options.upload_limit_bps = rates.upload_bps.map(|rate| u64::from(rate.get()));
            state.updated_at = Utc::now();
        }
        if let Some((bytes, metadata)) = manifest {
            self.inner.reattach(&entry, bytes, metadata).await?;
        }
        self.inner.persist_registration(&entry)
    }

    pub async fn set_sequential(&self, id: &str, sequential: bool) -> Result<(), TorrentError> {
        let _running = self.inner.running().await?;
        let entry = self.inner.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.inner.check_entry(&entry)?;
        {
            let mut state = entry.state.lock().unwrap();
            state.options.sequential = Some(sequential);
            if let Some(handle) = &state.handle {
                handle.set_sequential_download(sequential);
                handle.set_file_edge_priority(state.options.file_edge_priority(&self.inner.config));
            }
            state.updated_at = Utc::now();
        }
        self.inner.persist_registration(&entry)
    }

    pub fn stats(&self, id: &str) -> Result<TorrentStatsReport, TorrentError> {
        Ok(self.inner.entry(id)?.report(&self.inner))
    }

    pub fn peer_summary(&self, id: &str) -> Result<TorrentPeerSummary, TorrentError> {
        Ok(self.inner.entry(id)?.peer_summary(&self.inner))
    }

    pub fn snapshot(&self, id: &str) -> Result<TransferSnapshot, TorrentError> {
        self.stats(id).map(|stats| stats.snapshot)
    }

    pub fn list_snapshots(&self) -> Vec<TransferSnapshot> {
        self.inner
            .list_entries()
            .iter()
            .map(|entry| entry.report(&self.inner).snapshot)
            .collect()
    }

    pub async fn wait_until_initialized(
        &self,
        id: &str,
        timeout: Duration,
    ) -> Result<(), TorrentError> {
        self.wait_for(id, timeout, false).await
    }

    pub async fn wait_until_completed(
        &self,
        id: &str,
        timeout: Duration,
    ) -> Result<(), TorrentError> {
        self.wait_for(id, timeout, true).await
    }

    async fn wait_for(
        &self,
        id: &str,
        timeout: Duration,
        completion: bool,
    ) -> Result<(), TorrentError> {
        time::timeout(timeout, async {
            loop {
                self.inner.check_running()?;
                let report = self.stats(id)?;
                if let Some(error) = report.snapshot.error_message {
                    if let Some(paths) = self
                        .inner
                        .entry(id)?
                        .state
                        .lock()
                        .unwrap()
                        .existing_file_conflicts
                        .clone()
                    {
                        return Err(TorrentError::ExistingFileConflict { paths });
                    }
                    return Err(TorrentError::Session(error));
                }
                if (completion && report.finished) || (!completion && report.initialized) {
                    return Ok(());
                }
                time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .map_err(|_| TorrentError::InvalidState(format!("timed out waiting for torrent {id}")))?
    }

    pub async fn shutdown(&self) {
        let _exclusive = self.inner.lifecycle.write().await;
        if self.inner.shutting_down.swap(true, Ordering::AcqRel) || self.inner.stop.is_cancelled() {
            return;
        }
        struct CancelOnDrop<'a>(&'a CancellationToken);
        impl Drop for CancelOnDrop<'_> {
            fn drop(&mut self) {
                self.0.cancel();
            }
        }
        let _cancel_guard = CancelOnDrop(&self.inner.stop);
        let entries = self.inner.list_entries();
        for entry in &entries {
            entry.request_cancel_resolution();
            entry.evict_file_handles();
        }
        for entry in entries {
            let _operation = entry.operation.lock().await;
            entry.cancel_resolution().await;
            let handle = {
                let mut state = entry.state.lock().unwrap();
                state.options.start_paused = true;
                state.updated_at = Utc::now();
                state.handle.clone()
            };
            if let Some(handle) = handle {
                if handle.is_initializing() {
                    if let Err(error) = self.inner.detach_immediately(&entry, &handle).await {
                        tracing::warn!(id = %entry.id, %error, "could not cancel initializing torrent at shutdown");
                    }
                } else if let Err(error) = self.inner.pause_handle_and_record(&entry, &handle).await
                {
                    tracing::warn!(id = %entry.id, %error, "could not checkpoint torrent at shutdown");
                }
            }
        }
        self.inner.stop.cancel();
        self.inner.session.stop().await;
    }
}

impl Drop for TorrentManager {
    fn drop(&mut self) {
        self.inner.stop.cancel();
        for entry in self.inner.list_entries() {
            entry.evict_file_handles();
        }
    }
}

impl ManagerInner {
    async fn running(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>, TorrentError> {
        let guard = self.lifecycle.read().await;
        self.check_running()?;
        Ok(guard)
    }

    fn check_running(&self) -> Result<(), TorrentError> {
        if self.shutting_down.load(Ordering::Acquire) || self.stop.is_cancelled() {
            return Err(TorrentError::InvalidState(
                "torrent manager is stopped".into(),
            ));
        }
        Ok(())
    }

    fn is_ip_blocked(&self, ip: IpAddr) -> bool {
        let canonical = ip.to_canonical();
        self.blocklist
            .as_ref()
            .is_some_and(|list| list.contains(canonical))
            || self.banned_ips.read().unwrap().contains(&canonical)
    }

    pub(super) fn effective_excluded_patterns(
        &self,
        per_torrent: &ExcludedFilePatterns,
    ) -> ExcludedFilePatterns {
        let global = self.excluded_file_patterns.read().unwrap();
        if per_torrent.is_empty() {
            global.clone()
        } else if global.is_empty() {
            per_torrent.clone()
        } else {
            global.merged_with(per_torrent)
        }
    }

    fn merge_peer_hints(&self, target: &mut Vec<SocketAddr>, hints: &[SocketAddr]) {
        for &addr in hints {
            if validate_peer_ip(addr.ip(), self.config.allow_loopback).is_ok()
                && !self.is_ip_blocked(addr.ip())
                && !target.contains(&addr)
            {
                target.push(addr);
            }
        }
    }

    fn entry(&self, id: &str) -> Result<Arc<Entry>, TorrentError> {
        self.entries
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| TorrentError::NotFound(id.to_owned()))
    }

    fn check_entry(&self, entry: &Arc<Entry>) -> Result<(), TorrentError> {
        if Arc::ptr_eq(entry, &self.entry(&entry.id)?) {
            Ok(())
        } else {
            Err(TorrentError::NotFound(entry.id.clone()))
        }
    }

    fn list_entries(&self) -> Vec<Arc<Entry>> {
        self.entries.read().unwrap().values().cloned().collect()
    }

    fn insert(&self, entry: &Arc<Entry>) -> Result<(), TorrentError> {
        let mut entries = self.entries.write().unwrap();
        if entries.contains_key(&entry.id) {
            return Err(TorrentError::InvalidState(format!(
                "torrent {} is already registered",
                entry.id
            )));
        }
        self.load_usage(entry)?;
        entries.insert(entry.id.clone(), entry.clone());
        Ok(())
    }

    fn save_dir(&self, path: Option<&Path>) -> Result<PathBuf, TorrentError> {
        let base = &self.config.default_save_dir;
        match path {
            None => Ok(base.clone()),
            Some(p) if p.is_absolute() => {
                let stripped = strip_verbatim_disk_prefix(p)?;
                validate_local_path(&stripped)?;
                let output = std::path::absolute(&stripped)?;
                validate_save_directory(&output)?;
                Ok(output)
            }
            Some(p) => {
                validate_local_path(p)?;
                let output = base.join(p);
                validate_output(base, &output)?;
                Ok(output)
            }
        }
    }

    fn reserve_paths(
        &self,
        entry: &Entry,
        metadata: &TorrentMetadata,
        paths: &[PathBuf],
    ) -> Result<claims::Reservation, TorrentError> {
        self.claims.reserve(
            &entry.id,
            metadata
                .file_specs
                .iter()
                .zip(paths)
                .filter(|(file, _)| !file.is_padding)
                .map(|(_, path)| path.as_path()),
            [
                Some(self.ownership.directory()),
                self.config
                    .dht_persistence_path
                    .as_deref()
                    .and_then(Path::parent),
            ]
            .into_iter()
            .flatten(),
        )
    }

    async fn detach(
        &self,
        entry: &Entry,
        handle: &ManagedTorrent,
        deadline: time::Instant,
    ) -> Result<(), TorrentError> {
        if time::timeout_at(deadline, handle.wait_until_initialized())
            .await
            .is_err()
        {
            return Err(TorrentError::InvalidState(
                "torrent is still initializing; try again shortly".into(),
            ));
        }
        self.detach_immediately(entry, handle).await
    }

    async fn detach_immediately(
        &self,
        entry: &Entry,
        handle: &ManagedTorrent,
    ) -> Result<(), TorrentError> {
        handle.cancel_initialization();
        let live = handle.live();
        let id = TorrentIdOrHash::Id(handle.id());
        let result = self.session.delete(id, false).await.map_err(session_error);
        if result.is_ok() || self.session.get(id).is_none() {
            let mut state = entry.state.lock().unwrap();
            state.handle = None;
            state.live_storage = None;
            if let Some(access) = state.access.take() {
                access.set_paused(true);
                state.previous_seeding =
                    state.previous_seeding.saturating_add(access.seeding_time());
            }
            state.previous_uploads = state
                .previous_uploads
                .saturating_add(live.map_or(0, |live| live.get_uploaded_bytes()));
            state.peer_rate_samples.clear();
            state.download_speed.reset();
            state.upload_speed.reset();
            state.updated_at = Utc::now();
        }
        if let Err(error) = &result {
            entry.set_error(error);
        }
        result?;
        self.persist_usage(entry)
    }

    async fn reattach(
        &self,
        entry: &Entry,
        bytes: Bytes,
        metadata: Arc<TorrentMetadata>,
    ) -> Result<(), TorrentError> {
        let result = self.attach(entry, bytes, metadata, true, None).await;
        if let Err(error) = &result {
            entry.set_error(error);
        }
        result
    }

    async fn move_storage(&self, id: &str, new_save_dir: &Path) -> Result<(), TorrentError> {
        let _running = self.running().await?;
        let entry = self.entry(id)?;
        let _operation = entry.operation.lock().await;
        self.check_entry(&entry)?;
        let target_base = self.save_dir(Some(new_save_dir))?;
        let (old_base, old_dir, handle, manifest, selection) = {
            let state = entry.state.lock().unwrap();
            (
                state.base_save_dir.clone(),
                state.save_dir.clone(),
                state.handle.clone(),
                state.bytes.clone().zip(state.metadata.clone()),
                state.options.selected_file_indices.clone(),
            )
        };
        let Some((bytes, metadata)) = manifest else {
            fs::create_dir_all(&target_base)?;
            validate_save_directory(&target_base)?;
            self.persist_registration_in(&entry, Some(&target_base))?;
            let mut state = entry.state.lock().unwrap();
            state.base_save_dir = target_base.clone();
            state.save_dir = target_base;
            state.updated_at = Utc::now();
            return Ok(());
        };
        let target_dir = effective_torrent_dir(&target_base, &metadata)?;
        if claims::path_key(&old_dir)? == claims::path_key(&target_dir)? {
            return Ok(());
        }
        let target_paths = metadata
            .file_specs
            .iter()
            .map(|spec| safe_join_under(&target_dir, &spec.relative_path))
            .collect::<Result<Vec<_>, _>>()?;
        let _target_claims = self.reserve_paths(&entry, &metadata, &target_paths)?;
        validate_save_directory(&target_dir)?;
        if let Some(handle) = handle {
            self.detach(&entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                .await?;
        }
        let moved = tokio::task::spawn_blocking({
            let metadata = metadata.clone();
            let target_dir = target_dir.clone();
            let files = entry.files.clone();
            let target_base = target_base.clone();
            move || {
                let relocation = relocation::move_files(
                    old_dir,
                    target_dir,
                    (old_base, target_base),
                    &metadata,
                    &target_paths,
                    selection.as_deref(),
                    files,
                )?;
                Ok::<_, TorrentError>((relocation, target_paths))
            }
        })
        .await
        .map_err(|error| TorrentError::Session(format!("file move task failed: {error}")))
        .and_then(|result| result);
        let (relocation, target_paths) = match moved {
            Ok(moved) => moved,
            Err(error) => {
                entry.set_error(&error);
                return Err(error);
            }
        };
        if let Err(error) = self.persist_registration_in(&entry, Some(&target_base)) {
            let error = tokio::task::spawn_blocking(move || relocation.rollback(error))
                .await
                .unwrap_or_else(|error| {
                    TorrentError::Session(format!("storage rollback task failed: {error}"))
                });
            entry.set_error(&error);
            return Err(error);
        }
        let mut metadata = metadata;
        Arc::make_mut(&mut metadata).resolved_paths = target_paths;
        if let Err(error) = self
            .attach(
                &entry,
                bytes,
                metadata,
                true,
                Some((target_base, target_dir)),
            )
            .await
        {
            let error = tokio::task::spawn_blocking(move || relocation.rollback(error))
                .await
                .unwrap_or_else(|error| {
                    TorrentError::Session(format!("storage rollback task failed: {error}"))
                });
            let error = match self.persist_registration(&entry) {
                Ok(()) => error,
                Err(persist) => TorrentError::Session(format!(
                    "{error}. Could not restore the original torrent location: {persist}"
                )),
            };
            entry.set_error(&error);
            return Err(error);
        }
        relocation.cleanup();
        Ok(())
    }

    async fn attach(
        &self,
        entry: &Entry,
        bytes: Bytes,
        metadata: Arc<TorrentMetadata>,
        reuse_files: bool,
        save_dir: Option<(PathBuf, PathBuf)>,
    ) -> Result<(), TorrentError> {
        let (options, base_save_dir, save_dir, extra_trackers) = {
            let state = entry.state.lock().unwrap();
            let (base_save_dir, save_dir) = match save_dir {
                Some(target) => target,
                None => (state.base_save_dir.clone(), state.save_dir.clone()),
            };
            (
                state.options.clone(),
                base_save_dir,
                save_dir,
                state.extra_trackers.clone(),
            )
        };
        if metadata.info_hash_v1.map(hex::encode).as_deref() != Some(&entry.id) {
            return Err(TorrentError::Metadata(
                "resolved metadata does not match the BTv1 info hash".into(),
            ));
        }
        validate_engine_layout(&metadata)?;
        if let Some(indices) = &options.selected_file_indices {
            validate_selection(&metadata, indices)?;
        }
        let claims = self.reserve_paths(entry, &metadata, &metadata.resolved_paths)?;
        let trackers = if !self.config.offline_mode && self.config.enable_trackers {
            trackers::engine_trackers(
                tracker_urls(Some(&metadata), entry.magnet.as_ref(), &extra_trackers),
                false,
                self.config.allow_loopback,
            )
            .await
        } else {
            Vec::new()
        };
        let tiers = [trackers];
        let engine_bytes = engine_manifest(&bytes, Some((tiers[0].first(), &tiers)))?;
        let access = self.file_handles.for_torrent(options.start_paused);
        let live_storage = LiveStorageHandle::default();
        let factory = ConfinedStorageFactory::new(
            &base_save_dir,
            &save_dir,
            entry.bitmap.clone(),
            entry.magnet.is_some(),
            entry.files.clone(),
            access.clone(),
        )
        .with_live_paths(entry.path_overrides.clone(), live_storage.clone());
        let priority_order = compute_file_priority_order(&metadata, &options);
        let rqbit_options = factory.with_output(AddTorrentOptions {
            paused: options.start_paused,
            only_files: options.selected_file_indices.clone(),
            overwrite: options.overwrite && !reuse_files,
            first_and_last_pieces_first: Some(options.file_edge_priority(&self.config)),
            sequential_download: options.sequential.unwrap_or(self.config.default_sequential),
            file_priorities: Some(priority_order),
            initial_peers: (!metadata.private).then_some(options.initial_peers),
            ratelimits: limits(options.download_limit_bps, options.upload_limit_bps)?,
            ..Default::default()
        })?;
        *entry.bitmap.write().unwrap() = PieceBitmap::new(
            metadata.total_pieces,
            metadata.piece_length,
            metadata.total_bytes,
        );
        let response = self
            .session
            .add_torrent(AddTorrent::from_bytes(engine_bytes), Some(rqbit_options))
            .await
            .map_err(session_error)?;
        let AddTorrentResponse::Added(_, handle) = response else {
            return Err(TorrentError::InvalidState(
                "librqbit already manages this torrent".into(),
            ));
        };
        let mut state = entry.state.lock().unwrap();
        state.base_save_dir = base_save_dir;
        state.save_dir = save_dir;
        state.bytes = Some(bytes);
        state.options.overwrite = false;
        state.access = Some(access);
        state.live_storage = Some(live_storage);
        if metadata.private {
            state.options.initial_peers.clear();
        }
        state.metadata = Some(metadata);
        state.handle = Some(handle);
        state.claims = Some(claims);
        state.peer_rate_samples.clear();
        state.download_speed.reset();
        state.upload_speed.reset();
        state.error = None;
        state.existing_file_conflicts = None;
        state.bitmap_synced = false;
        state.updated_at = Utc::now();
        Ok(())
    }

    fn start_resolution(self: &Arc<Self>, entry: &Arc<Entry>) {
        let mut state = entry.state.lock().unwrap();
        state.error = None;
        state.existing_file_conflicts = None;
        let Some(magnet) = &entry.magnet else {
            return;
        };
        if self.config.offline_mode {
            return;
        }
        let use_trackers = self.config.enable_trackers
            && (!magnet.trackers.is_empty() || !state.extra_trackers.is_empty());
        if state.options.start_paused
            || (!self.config.enable_dht && !use_trackers && state.options.initial_peers.is_empty())
        {
            return;
        }
        let magnet = magnet.clone();
        let extra_trackers = state.extra_trackers.clone();
        let save_dir = state.save_dir.clone();
        let initial_peers = state.options.initial_peers.clone();
        let token = self.stop.child_token();
        let cancel = token.clone();
        let manager = self.clone();
        let entry = entry.clone();
        let task = tokio::spawn(async move {
            let resolve = async {
                let trackers = manager
                    .magnet_trackers(&magnet, &extra_trackers, false)
                    .await;
                let uri = magnet.v1_uri(&trackers).ok_or_else(unsupported_v2)?;
                let response = manager
                    .session
                    .add_torrent(
                        AddTorrent::from_url(uri),
                        Some(AddTorrentOptions {
                            list_only: true,
                            initial_peers: Some(initial_peers),
                            output_folder: Some(save_dir.to_string_lossy().into_owned()),
                            ..Default::default()
                        }),
                    )
                    .await?;
                Ok::<_, anyhow::Error>((response, trackers))
            };
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                result = time::timeout(manager.config.magnet_metadata_timeout, resolve) => result,
            };
            let _operation = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                guard = entry.operation.lock() => guard,
            };
            if cancel.is_cancelled() || entry.state.lock().unwrap().options.start_paused {
                return;
            }
            let result = async {
                let (response, trackers) =
                    result.map_err(resolution_timeout)?.map_err(session_error)?;
                if cancel.is_cancelled() {
                    return Ok(());
                }
                manager
                    .finish_resolution(&entry, resolved_magnet(response)?, &trackers)
                    .await
            }
            .await;
            if let Err(error) = result {
                if !cancel.is_cancelled() {
                    tracing::debug!(id = %entry.id, %error, "magnet resolution failed");
                    entry.set_error(&error);
                }
            }
        });
        state.resolution = Some((token, task));
    }

    async fn magnet_trackers(
        &self,
        magnet: &ParsedMagnet,
        extra_trackers: &[String],
        udp_only: bool,
    ) -> Vec<String> {
        if !self.config.offline_mode && self.config.enable_trackers {
            trackers::engine_trackers(
                magnet.trackers.iter().chain(extra_trackers),
                udp_only,
                self.config.allow_loopback,
            )
            .await
        } else {
            Vec::new()
        }
    }

    async fn finish_resolution(
        &self,
        entry: &Entry,
        resolved: librqbit::ListOnlyResponse,
        trackers: &[String],
    ) -> Result<(), TorrentError> {
        let save_dir = entry.state.lock().unwrap().base_save_dir.clone();
        let mut metadata =
            crate::metadata::parse_wire_metadata(&resolved.torrent_bytes, &save_dir)?;
        if let Some(magnet) = &entry.magnet {
            validate_magnet_hashes(magnet, &metadata)?;
        }
        let effective_save_dir = effective_torrent_dir(&save_dir, &metadata)?;
        if effective_save_dir != save_dir {
            reresolve_metadata_paths(&mut metadata, &effective_save_dir)?;
        }
        if self.config.enable_trackers {
            metadata.announce = None;
            metadata.announce_list.clear();
            merge_metadata_trackers(&mut metadata, trackers);
        }
        {
            let mut state = entry.state.lock().unwrap();
            if !metadata.private {
                let peers = &mut state.options.initial_peers;
                peers.extend(resolved.seen_peers);
                peers.sort_unstable();
                peers.dedup();
            }
            if state.options.selected_file_indices.is_none() {
                let effective_exclusions =
                    self.effective_excluded_patterns(&state.options.excluded_file_patterns);
                apply_excluded_patterns_to_options(
                    &metadata,
                    &effective_exclusions,
                    &mut state.options,
                );
            }
            normalize_initial_priorities(&metadata, &mut state.options)?;
        }
        self.attach(
            entry,
            resolved.torrent_bytes,
            Arc::new(metadata),
            false,
            Some((save_dir, effective_save_dir)),
        )
        .await?;
        self.persist_registration(entry)
    }

    async fn pause_handle_and_record(
        &self,
        entry: &Entry,
        handle: &Arc<ManagedTorrent>,
    ) -> Result<(), TorrentError> {
        if let Some(live) = handle.live() {
            self.session.pause(handle).await.map_err(session_error)?;
            let uploaded = live.get_uploaded_bytes();
            let mut state = entry.state.lock().unwrap();
            state.previous_uploads = state.previous_uploads.saturating_add(uploaded);
            state.peer_rate_samples.clear();
            state.download_speed.reset();
            state.upload_speed.reset();
            state.updated_at = Utc::now();
        }
        if let Some(access) = &entry.state.lock().unwrap().access {
            access.set_paused(true);
        }
        self.persist_usage(entry)
    }

    async fn pause_entry(self: &Arc<Self>, entry: &Arc<Entry>) -> Result<(), TorrentError> {
        entry.cancel_resolution().await;
        let handle = {
            let mut state = entry.state.lock().unwrap();
            state.options.start_paused = true;
            state.download_speed.reset();
            state.upload_speed.reset();
            state.updated_at = Utc::now();
            if let Some(access) = &state.access {
                access.set_paused(true);
            }
            state.handle.clone()
        };
        if let Some(handle) = handle {
            if handle.live().is_some() {
                self.pause_handle_and_record(entry, &handle).await?;
            } else if handle.is_initializing() {
                self.detach_immediately(entry, &handle).await?;
            }
        }
        Ok(())
    }

    async fn stop_entry(self: &Arc<Self>, entry: &Arc<Entry>) -> Result<(), TorrentError> {
        entry.cancel_resolution().await;
        let handle = {
            let mut state = entry.state.lock().unwrap();
            state.options.start_paused = true;
            state.download_speed.reset();
            state.upload_speed.reset();
            state.updated_at = Utc::now();
            if let Some(access) = &state.access {
                access.set_paused(true);
            }
            state.handle.clone()
        };
        if let Some(handle) = handle {
            self.detach_immediately(entry, &handle).await?;
        }
        Ok(())
    }

    async fn update_selection(
        &self,
        entry: &Entry,
        indices: HashSet<usize>,
    ) -> Result<(), TorrentError> {
        let (handle, bytes, metadata, previous, previous_priorities) = {
            let state = entry.state.lock().unwrap();
            (
                state.handle.clone(),
                state.bytes.clone(),
                state.metadata.clone().ok_or_else(unresolved)?,
                state.options.selected_file_indices.clone(),
                state.options.file_priorities.clone(),
            )
        };
        let mut indices: Vec<_> = indices.into_iter().collect();
        indices.sort_unstable();
        validate_selection(&metadata, &indices)?;
        if previous.as_ref() == Some(&indices) {
            return Ok(());
        }
        if let Some(handle) = handle {
            let bytes = bytes.ok_or_else(unresolved)?;
            check_selected_destinations(&metadata, Some(&indices), false, &entry.files)?;
            self.detach(entry, &handle, time::Instant::now() + RATE_LIMIT_WAIT)
                .await?;
            {
                let mut state = entry.state.lock().unwrap();
                state.options.selected_file_indices = Some(indices.clone());
                let selected_set: HashSet<usize> = indices.into_iter().collect();
                for (idx, file) in metadata.file_specs.iter().enumerate() {
                    if file.is_padding {
                        continue;
                    }
                    if !selected_set.contains(&idx) {
                        state
                            .options
                            .file_priorities
                            .insert(idx, FilePriority::Skip);
                    } else if state.options.file_priorities.get(&idx) == Some(&FilePriority::Skip) {
                        state.options.file_priorities.remove(&idx);
                    }
                }
                state.updated_at = Utc::now();
            }
            if let Err(error) = self
                .attach(entry, bytes.clone(), metadata.clone(), true, None)
                .await
            {
                {
                    let mut state = entry.state.lock().unwrap();
                    state.options.selected_file_indices = previous;
                    state.options.file_priorities = previous_priorities;
                }
                self.reattach(entry, bytes, metadata).await?;
                return Err(error);
            }
        } else {
            let mut state = entry.state.lock().unwrap();
            state.options.selected_file_indices = Some(indices.clone());
            let selected_set: HashSet<usize> = indices.into_iter().collect();
            for (idx, file) in metadata.file_specs.iter().enumerate() {
                if file.is_padding {
                    continue;
                }
                if !selected_set.contains(&idx) {
                    state
                        .options
                        .file_priorities
                        .insert(idx, FilePriority::Skip);
                } else if state.options.file_priorities.get(&idx) == Some(&FilePriority::Skip) {
                    state.options.file_priorities.remove(&idx);
                }
            }
            state.updated_at = Utc::now();
        }
        self.persist_registration(entry)
    }
}

impl TorrentAddOptions {
    fn file_edge_priority(&self, config: &TorrentManagerConfig) -> bool {
        self.first_and_last_pieces_first
            .unwrap_or_else(|| self.sequential.unwrap_or(config.default_sequential))
    }
}

impl EntryState {
    fn seeding_time(&self) -> Duration {
        self.previous_seeding.saturating_add(
            self.access
                .as_ref()
                .map_or(Duration::ZERO, |access| access.seeding_time()),
        )
    }
}

impl Entry {
    fn new(
        id: String,
        source: String,
        base_save_dir: PathBuf,
        save_dir: PathBuf,
        magnet: Option<ParsedMagnet>,
        mut options: TorrentAddOptions,
        files: PayloadFiles,
    ) -> Self {
        if let Some(indices) = &mut options.selected_file_indices {
            indices.sort_unstable();
            indices.dedup();
        }
        options.max_other_seeds = normalize_max_other_seeds(options.max_other_seeds);
        let created_at = Utc::now();
        Self {
            id,
            source,
            magnet,
            created_at,
            operation: AsyncMutex::new(()),
            bitmap: Arc::new(RwLock::new(PieceBitmap::new(0, 0, 0))),
            files,
            path_overrides: Arc::new(RwLock::new(BTreeMap::new())),
            state: Mutex::new(EntryState {
                base_save_dir,
                save_dir,
                options,
                metadata: None,
                bytes: None,
                handle: None,
                claims: None,
                resolution: None,
                error: None,
                existing_file_conflicts: None,
                bitmap_synced: false,
                completed_at: None,
                reset_completion_after_recheck: false,
                extra_trackers: Vec::new(),
                previous_uploads: 0,
                previous_seeding: Duration::ZERO,
                saved_usage: persistence::Usage::default(),
                access: None,
                live_storage: None,
                seen_peers: 0,
                peer_rate_samples: HashMap::new(),
                download_speed: SpeedSmoother::default(),
                upload_speed: SpeedSmoother::default(),
                updated_at: created_at,
            }),
        }
    }

    fn metadata(&self) -> Result<Arc<TorrentMetadata>, TorrentError> {
        self.state
            .lock()
            .unwrap()
            .metadata
            .clone()
            .ok_or_else(unresolved)
    }

    fn set_error(&self, error: &TorrentError) {
        let mut state = self.state.lock().unwrap();
        state.error = Some(error.to_string());
        state.existing_file_conflicts = match error {
            TorrentError::ExistingFileConflict { paths } => Some(paths.clone()),
            _ => None,
        };
        state.updated_at = Utc::now();
    }

    fn evict_file_handles(&self) {
        if let Some(access) = &self.state.lock().unwrap().access {
            access.set_paused(true);
        }
    }

    fn request_cancel_resolution(&self) {
        if let Some((token, _)) = &self.state.lock().unwrap().resolution {
            token.cancel();
        }
    }

    async fn cancel_resolution(&self) {
        let resolution = self.state.lock().unwrap().resolution.take();
        if let Some((token, task)) = resolution {
            token.cancel();
            let _ = task.await;
        }
    }
}

fn is_magnet_source(source: &str) -> bool {
    is_magnet_or_info_hash_source(source)
}

fn resolution_timeout(_: time::error::Elapsed) -> TorrentError {
    TorrentError::Session("magnet metadata resolution timed out".into())
}

fn resolved_magnet(
    response: AddTorrentResponse,
) -> Result<librqbit::ListOnlyResponse, TorrentError> {
    match response {
        AddTorrentResponse::ListOnly(resolved) => Ok(resolved),
        _ => Err(TorrentError::InvalidState(
            "expected resolved magnet metadata".into(),
        )),
    }
}

fn validate_magnet_hashes(
    magnet: &ParsedMagnet,
    metadata: &TorrentMetadata,
) -> Result<(), TorrentError> {
    let v1 = magnet
        .info_hash_v1_hex
        .as_deref()
        .ok_or_else(unsupported_v2)?;
    if metadata.info_hash_v1.map(hex::encode).as_deref() != Some(v1) {
        return Err(TorrentError::Metadata(
            "resolved metadata does not match the BTv1 info hash".into(),
        ));
    }
    if let Some(v2) = magnet.info_hash_v2_hex.as_deref() {
        if metadata.info_hash_v2.map(hex::encode).as_deref() != Some(v2) {
            return Err(TorrentError::Metadata(
                "resolved metadata does not match the BTv2 info hash".into(),
            ));
        }
    }
    Ok(())
}

fn torrent_trackers(
    metadata: Option<&TorrentMetadata>,
    magnet: Option<&ParsedMagnet>,
    extra_trackers: &[String],
) -> Vec<String> {
    let mut seen = HashSet::new();
    tracker_urls(metadata, magnet, extra_trackers)
        .filter(|tracker| seen.insert(tracker.as_str()))
        .take(64)
        .cloned()
        .collect()
}

fn tracker_urls<'a>(
    metadata: Option<&'a TorrentMetadata>,
    magnet: Option<&'a ParsedMagnet>,
    extra_trackers: &'a [String],
) -> impl Iterator<Item = &'a String> {
    metadata
        .into_iter()
        .flat_map(|metadata| {
            metadata
                .announce
                .iter()
                .chain(metadata.announce_list.iter().flatten())
        })
        .chain(magnet.into_iter().flat_map(|magnet| &magnet.trackers))
        .chain(extra_trackers)
}

fn merge_metadata_trackers(metadata: &mut TorrentMetadata, urls: &[String]) {
    let mut seen: HashSet<_> = tracker_urls(Some(metadata), None, &[]).collect();
    let added: Vec<_> = urls
        .iter()
        .filter(|url| seen.insert(url))
        .cloned()
        .collect();
    if !added.is_empty() {
        metadata.announce_list.push(added);
        if metadata.announce.is_none() {
            metadata.announce = metadata.announce_list.iter().flatten().next().cloned();
        }
    }
}

fn engine_manifest(
    bytes: &[u8],
    trackers: Option<(Option<&String>, &[Vec<String>])>,
) -> Result<Bytes, TorrentError> {
    use crate::bencode::{decode_with_info, encode, BencodeValue as Value};

    let (root, info) = decode_with_info(bytes)?;
    let mut output = b"d".to_vec();
    if let Some((announce, announce_list)) = trackers {
        let tracker = |url: &String| Value::Bytes(url.as_bytes().to_vec());
        if let Some(url) = announce {
            output.extend_from_slice(b"8:announce");
            output.extend(encode(&tracker(url)));
        }
        if !announce_list.is_empty() {
            let mut seen = HashSet::new();
            let mut tiers: Vec<_> = announce_list
                .iter()
                .map(|tier| {
                    tier.iter()
                        .filter(|url| seen.insert(url.as_str()))
                        .map(tracker)
                        .collect::<Vec<_>>()
                })
                .filter(|tier| !tier.is_empty())
                .map(Value::List)
                .collect();
            // librqbit reads announce-list in preference to announce.
            if let Some(url) = announce.filter(|url| !seen.contains(url.as_str())) {
                tiers.insert(0, Value::List(vec![tracker(url)]));
            }
            if !tiers.is_empty() {
                output.extend_from_slice(b"13:announce-list");
                output.extend(encode(&Value::List(tiers)));
            }
        }
    }
    // Keep the exact info bytes for the hash and retain hybrid piece layers.
    output.extend_from_slice(b"4:info");
    output.extend_from_slice(
        info.ok_or_else(|| TorrentError::Metadata("missing info dictionary".into()))?,
    );
    if let Value::Dict(root) = root {
        if let Some(layers) = root.get(b"piece layers".as_slice()) {
            output.extend_from_slice(b"12:piece layers");
            output.extend(encode(layers));
        }
    }
    output.push(b'e');
    Ok(output.into())
}

fn validate_socks_proxy(raw: Option<&str>) -> Result<Option<String>, TorrentError> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let invalid = || TorrentError::InvalidState("invalid SOCKS proxy URL".into());
    let mut url = Url::parse(raw).map_err(|_| invalid())?;
    if raw.chars().any(char::is_control)
        || !matches!(url.scheme(), "socks5" | "socks5h")
        || url.host_str().is_none_or(str::is_empty)
        || url.port().is_none_or(|port| port == 0)
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid());
    }
    // librqbit 8.1.1's peer connector accepts only the socks5 spelling.
    if url.scheme() == "socks5h" {
        url.set_scheme("socks5").map_err(|()| invalid())?;
    }
    Ok(Some(url.into()))
}

fn limits(down: Option<u64>, up: Option<u64>) -> Result<LimitsConfig, TorrentError> {
    fn limit(rate: Option<u64>) -> Result<Option<NonZeroU32>, TorrentError> {
        let rate = rate.unwrap_or(0);
        if rate != 0 && rate < 16 * 1024 {
            return Err(TorrentError::Unsupported(
                "rate limit must fit one 16 KiB BitTorrent request per second".into(),
            ));
        }
        let rate = u32::try_from(rate).map_err(|_| {
            TorrentError::Unsupported("rate limit exceeds librqbit's u32 range".into())
        })?;
        Ok(NonZeroU32::new(rate))
    }
    Ok(LimitsConfig {
        download_bps: limit(down)?,
        upload_bps: limit(up)?,
    })
}

fn validate_selection(metadata: &TorrentMetadata, indices: &[usize]) -> Result<(), TorrentError> {
    if indices.is_empty() {
        return Err(TorrentError::InvalidState(
            "at least one file must be selected".into(),
        ));
    }
    for &index in indices {
        let file = metadata
            .file_specs
            .get(index)
            .ok_or_else(|| TorrentError::NotFound(format!("file index {index}")))?;
        if file.is_padding {
            return Err(TorrentError::InvalidState(format!(
                "padding file {index} is not selectable"
            )));
        }
    }
    Ok(())
}

fn validate_engine_layout(metadata: &TorrentMetadata) -> Result<(), TorrentError> {
    const BLOCK: u64 = 16 * 1024;
    let unsupported = || {
        TorrentError::Unsupported("file or piece lengths exceed librqbit's supported layout".into())
    };
    let pieces = u64::from(u32::try_from(metadata.total_pieces).map_err(|_| unsupported())?);
    let piece_length = u64::from(u32::try_from(metadata.piece_length).map_err(|_| unsupported())?);
    let full_pieces = pieces.checked_sub(1).ok_or_else(unsupported)?;
    let last_piece = metadata.total_bytes - full_pieces * piece_length;
    if u32::try_from(full_pieces * piece_length.div_ceil(BLOCK) + last_piece.div_ceil(BLOCK))
        .is_err()
    {
        return Err(unsupported());
    }
    Ok(())
}

async fn read_torrent_file(path: &Path) -> Result<Vec<u8>, TorrentError> {
    if path.as_os_str().is_empty() {
        return Err(PathSecurityError::Empty.into());
    }
    let mut saw_prefix = false;
    let mut saw_root = false;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) => saw_prefix = true,
            std::path::Component::RootDir => saw_root = true,
            std::path::Component::Normal(part) => {
                let text = part.to_str().ok_or(PathSecurityError::InvalidCharacter)?;
                if text.contains('\0') {
                    return Err(PathSecurityError::NulByte.into());
                }
                if text.contains(':') {
                    return Err(PathSecurityError::NtfsAlternateDataStream.into());
                }
            }
            std::path::Component::CurDir | std::path::Component::ParentDir => {}
        }
    }
    if saw_prefix && !saw_root {
        return Err(PathSecurityError::NtfsAlternateDataStream.into());
    }
    let abs_path = std::path::absolute(path)?;
    reject_existing_links(&abs_path)?;
    let meta = tokio::fs::symlink_metadata(&abs_path).await?;
    if is_link(&meta) {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    if !meta.file_type().is_file() {
        return Err(TorrentError::Metadata(
            "torrent source must be a regular file".into(),
        ));
    }
    if meta.len() > MAX_TORRENT_BYTES as u64 {
        return Err(TorrentError::Metadata(format!(
            "torrent manifest exceeds maximum size of {MAX_TORRENT_BYTES} bytes"
        )));
    }
    let std_file = {
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        opts.open(&abs_path)?
    };
    let file = tokio::fs::File::from_std(std_file);
    let actual_meta = file.metadata().await?;
    if is_link(&actual_meta) {
        return Err(PathSecurityError::EscapesBaseDir.into());
    }
    if !actual_meta.file_type().is_file() || actual_meta.len() > MAX_TORRENT_BYTES as u64 {
        return Err(TorrentError::Metadata(format!(
            "torrent manifest exceeds maximum size of {MAX_TORRENT_BYTES} bytes"
        )));
    }
    let mut buf = Vec::with_capacity(usize::try_from(actual_meta.len()).unwrap_or(0));
    let mut limited = file.take((MAX_TORRENT_BYTES + 1) as u64);
    limited.read_to_end(&mut buf).await?;
    if buf.len() > MAX_TORRENT_BYTES {
        return Err(TorrentError::Metadata(format!(
            "torrent manifest exceeds maximum size of {MAX_TORRENT_BYTES} bytes"
        )));
    }
    Ok(buf)
}

fn check_selected_destinations(
    metadata: &TorrentMetadata,
    selected: Option<&[usize]>,
    overwrite: bool,
    files: &PayloadFiles,
) -> Result<(), TorrentError> {
    crate::storage::check_destinations(
        metadata
            .file_specs
            .iter()
            .zip(&metadata.resolved_paths)
            .enumerate()
            .filter(|(index, (file, _))| {
                !file.is_padding && selected.is_none_or(|s| s.binary_search(index).is_ok())
            })
            .map(|(index, (file, path))| (index, Path::new(&file.relative_path), path)),
        overwrite,
        files,
    )
}

fn cleanup_deleted_files(
    base: &Path,
    metadata: &TorrentMetadata,
    files: &PayloadFiles,
    mut custom_deleter: Option<PayloadDeleter<'_>>,
) -> Result<Vec<PathBuf>, TorrentError> {
    let mut skipped = Vec::new();
    for (index, (file, path)) in metadata
        .file_specs
        .iter()
        .zip(&metadata.resolved_paths)
        .enumerate()
    {
        if file.is_padding {
            continue;
        }
        // Ownership verification inside `remove_owned_payload` protects pre-existing user files
        // while ensuring previously-owned deselected files are never orphaned on disk.
        let deleted = remove_owned_payload(
            path,
            Path::new(&file.relative_path),
            index,
            files,
            custom_deleter
                .as_mut()
                .map(|f| &mut **f as &mut dyn FnMut(&Path) -> std::io::Result<()>),
        )?;
        if !deleted {
            skipped.push(path.clone());
        }
    }
    cleanup_created_dirs(base, files)?;
    Ok(skipped)
}

fn effective_torrent_dir(
    save_dir: &Path,
    metadata: &TorrentMetadata,
) -> Result<PathBuf, TorrentError> {
    if !metadata.multi_file {
        return Ok(save_dir.to_path_buf());
    }
    let Some(folder_name) = metadata
        .name
        .as_deref()
        .and_then(|name| slipstream_protocol::sanitize_filename(name).ok())
        .filter(|name| !name.is_empty())
    else {
        return Ok(save_dir.to_path_buf());
    };
    let already_named = save_dir
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|existing| {
            #[cfg(windows)]
            {
                existing.eq_ignore_ascii_case(&folder_name)
            }
            #[cfg(not(windows))]
            {
                existing == folder_name
            }
        });
    if already_named {
        return Ok(save_dir.to_path_buf());
    }
    safe_join_under(save_dir, &folder_name).map_err(TorrentError::from)
}

fn reresolve_metadata_paths(
    metadata: &mut TorrentMetadata,
    save_dir: &Path,
) -> Result<(), TorrentError> {
    metadata.resolved_paths = metadata
        .file_specs
        .iter()
        .map(|spec| safe_join_under(save_dir, &spec.relative_path))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(())
}

fn prepare_dht_persistence(path: &Path) -> Result<PathBuf, TorrentError> {
    let path = strip_verbatim_disk_prefix(path)?;
    validate_local_path(&path)?;
    let path = std::path::absolute(path)?;
    let parent = path.parent().ok_or(PathSecurityError::EscapesBaseDir)?;
    let dir = parent.join("dht-state");
    validate_save_directory(&dir)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    validate_save_directory(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if fs::metadata(&dir)?.permissions().mode() & 0o077 != 0 {
            return Err(TorrentError::InvalidState(
                "DHT state directory is not private".into(),
            ));
        }
    }
    // librqbit also opens dht.json.tmp.<pid> with truncation.
    for child in fs::read_dir(&dir)? {
        let path = child?.path();
        payload_identity(&open_regular_file(&path)?)?;
    }
    let file_name = path.file_name().ok_or(PathSecurityError::EscapesBaseDir)?;
    Ok(safe_join_under(
        &dir,
        crate::storage::path_text(Path::new(file_name))?,
    )?)
}

fn strip_verbatim_disk_prefix(path: &Path) -> Result<PathBuf, TorrentError> {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            if let Prefix::VerbatimDisk(drive) = prefix.kind() {
                if !matches!(components.next(), Some(Component::RootDir)) {
                    return Err(PathSecurityError::EscapesBaseDir.into());
                }
                let mut normalized = PathBuf::from(format!("{}:\\", char::from(drive)));
                for component in components {
                    let Component::Normal(part) = component else {
                        return Err(PathSecurityError::Traversal.into());
                    };
                    let part = crate::storage::path_text(Path::new(part))?;
                    if part.contains([':', '/', '\\']) || part.ends_with(['.', ' ']) {
                        return Err(PathSecurityError::InvalidCharacter.into());
                    }
                    normalized.push(part);
                }
                return Ok(normalized);
            }
        }
    }
    Ok(path.to_path_buf())
}

fn unresolved() -> TorrentError {
    TorrentError::InvalidState("torrent metadata is not resolved".into())
}

fn unsupported_v2() -> TorrentError {
    TorrentError::Unsupported("librqbit v8.1.1 requires a BTv1 info hash for transfers".into())
}

pub(super) fn effective_file_priority(
    options: &TorrentAddOptions,
    file_index: usize,
) -> FilePriority {
    if options
        .selected_file_indices
        .as_ref()
        .is_some_and(|indices| indices.binary_search(&file_index).is_err())
    {
        return FilePriority::Skip;
    }
    options
        .file_priorities
        .get(&file_index)
        .copied()
        .unwrap_or(FilePriority::Normal)
}

fn apply_excluded_patterns_to_options(
    metadata: &TorrentMetadata,
    patterns: &ExcludedFilePatterns,
    options: &mut TorrentAddOptions,
) -> Vec<usize> {
    // Only apply automatic exclusion patterns when no explicit file selection was provided
    // (preserving manual user overrides from Preview or explicit `selected_file_indices`).
    if patterns.is_empty() || options.selected_file_indices.is_some() {
        return Vec::new();
    }
    let mut excluded = Vec::new();
    for (index, spec) in metadata.file_specs.iter().enumerate() {
        if spec.is_padding {
            continue;
        }
        if patterns.is_excluded(&spec.relative_path) {
            excluded.push(index);
            options.file_priorities.insert(index, FilePriority::Skip);
        }
    }
    if !excluded.is_empty() {
        let excluded_set: HashSet<usize> = excluded.iter().copied().collect();
        let mut selected: Vec<usize> = metadata
            .file_specs
            .iter()
            .enumerate()
            .filter(|(idx, spec)| !spec.is_padding && !excluded_set.contains(idx))
            .map(|(idx, _)| idx)
            .collect();
        selected.sort_unstable();
        selected.dedup();
        options.selected_file_indices = Some(selected);
    }
    excluded
}

fn normalize_initial_priorities(
    metadata: &TorrentMetadata,
    options: &mut TorrentAddOptions,
) -> Result<(), TorrentError> {
    if options.file_priorities.is_empty() {
        return Ok(());
    }
    for &index in options.file_priorities.keys() {
        validate_selection(metadata, &[index])?;
    }
    let has_skip = options
        .file_priorities
        .values()
        .any(|priority| *priority == FilePriority::Skip);
    if has_skip {
        let mut selected: HashSet<usize> = match &options.selected_file_indices {
            Some(indices) => indices.iter().copied().collect(),
            None => metadata
                .file_specs
                .iter()
                .enumerate()
                .filter(|(_, spec)| !spec.is_padding)
                .map(|(index, _)| index)
                .collect(),
        };
        for (&index, &priority) in &options.file_priorities {
            if priority == FilePriority::Skip {
                selected.remove(&index);
            } else {
                selected.insert(index);
            }
        }
        let mut sorted: Vec<usize> = selected.into_iter().collect();
        sorted.sort_unstable();
        validate_selection(metadata, &sorted)?;
        options.selected_file_indices = Some(sorted);
    }
    Ok(())
}

fn compute_file_priority_order(
    metadata: &TorrentMetadata,
    options: &TorrentAddOptions,
) -> Vec<usize> {
    let mut order: Vec<(Reverse<FilePriority>, usize)> = metadata
        .file_specs
        .iter()
        .enumerate()
        .filter(|(_, spec)| !spec.is_padding)
        .filter_map(|(index, _)| {
            let priority = effective_file_priority(options, index);
            (priority != FilePriority::Skip).then_some((Reverse(priority), index))
        })
        .collect();
    order.sort_unstable();
    order.into_iter().map(|(_, index)| index).collect()
}

pub(super) fn apply_path_overrides(
    metadata: &mut TorrentMetadata,
    save_dir: &Path,
    overrides: &BTreeMap<usize, String>,
) -> Result<(), TorrentError> {
    if overrides.is_empty() {
        return Ok(());
    }
    for (&index, rel) in overrides {
        let validated = validate_relative_path(rel)?;
        let spec = metadata
            .file_specs
            .get_mut(index)
            .ok_or_else(|| TorrentError::NotFound(format!("file index {index}")))?;
        if spec.is_padding {
            return Err(TorrentError::InvalidState(format!(
                "padding file {index} cannot be renamed"
            )));
        }
        spec.relative_path = validated.clone();
        if let Some(entry) = metadata.files.get_mut(index) {
            entry.relative_path = validated;
        }
    }
    validate_proposed_layout(&metadata.file_specs)?;
    reresolve_metadata_paths(metadata, save_dir)
}

fn validate_proposed_layout(files: &[crate::TorrentFileSpec]) -> Result<(), TorrentError> {
    let mut paths = BTreeSet::new();
    for file in files.iter().filter(|file| !file.is_padding) {
        let key = file.relative_path.to_uppercase();
        if !paths.insert(key) {
            return Err(TorrentError::InvalidState(
                "target path collides with an existing file in this torrent".into(),
            ));
        }
    }
    for key in &paths {
        for (index, _) in key.match_indices('/') {
            if paths.contains(&key[..index]) {
                return Err(TorrentError::InvalidState(
                    "target path conflicts with a file or directory in this torrent".into(),
                ));
            }
        }
    }
    Ok(())
}

fn export_tracker_tiers(
    metadata: &TorrentMetadata,
    magnet: Option<&ParsedMagnet>,
    extra_trackers: &[String],
) -> (Option<String>, Vec<Vec<String>>) {
    let mut seen: HashSet<String> = HashSet::new();
    let mut tiers: Vec<Vec<String>> = Vec::new();
    for tier in &metadata.announce_list {
        let deduped: Vec<String> = tier
            .iter()
            .filter(|url| seen.insert((*url).clone()))
            .cloned()
            .collect();
        if !deduped.is_empty() {
            tiers.push(deduped);
        }
    }
    if let Some(primary) = metadata.announce.as_ref() {
        if seen.insert(primary.clone()) {
            tiers.insert(0, vec![primary.clone()]);
        }
    }
    if let Some(magnet) = magnet {
        let magnet_tier: Vec<String> = magnet
            .trackers
            .iter()
            .filter(|url| seen.insert((*url).clone()))
            .cloned()
            .collect();
        if !magnet_tier.is_empty() {
            tiers.push(magnet_tier);
        }
    }
    let extra_tier: Vec<String> = extra_trackers
        .iter()
        .filter(|url| seen.insert((*url).clone()))
        .cloned()
        .collect();
    if !extra_tier.is_empty() {
        tiers.push(extra_tier);
    }
    let announce = metadata
        .announce
        .clone()
        .or_else(|| tiers.first().and_then(|tier| tier.first()).cloned());
    (announce, tiers)
}

fn export_manifest(
    bytes: &[u8],
    trackers: Option<(Option<&String>, &[Vec<String>])>,
    web_seeds: &[String],
    comment: Option<&str>,
    created_by: Option<&str>,
) -> Result<Vec<u8>, TorrentError> {
    use crate::bencode::{decode_with_info, encode, BencodeValue as Value};

    let (root, info) = decode_with_info(bytes)?;
    let info_raw = info.ok_or_else(|| TorrentError::Metadata("missing info dictionary".into()))?;
    let mut fields: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

    if let Some((announce, announce_list)) = trackers {
        let tracker = |url: &String| Value::Bytes(url.as_bytes().to_vec());
        if let Some(url) = announce {
            fields.insert(b"announce".to_vec(), encode(&tracker(url)));
        }
        if !announce_list.is_empty() {
            let mut seen = HashSet::new();
            let mut tiers: Vec<_> = announce_list
                .iter()
                .map(|tier| {
                    tier.iter()
                        .filter(|url| seen.insert(url.as_str()))
                        .map(tracker)
                        .collect::<Vec<_>>()
                })
                .filter(|tier| !tier.is_empty())
                .map(Value::List)
                .collect();
            if let Some(url) = announce.filter(|url| !seen.contains(url.as_str())) {
                tiers.insert(0, Value::List(vec![tracker(url)]));
            }
            if !tiers.is_empty() {
                fields.insert(b"announce-list".to_vec(), encode(&Value::List(tiers)));
            }
        }
    }
    if let Some(comment) = comment {
        fields.insert(
            b"comment".to_vec(),
            encode(&Value::Bytes(comment.as_bytes().to_vec())),
        );
    }
    if let Some(created_by) = created_by {
        fields.insert(
            b"created by".to_vec(),
            encode(&Value::Bytes(created_by.as_bytes().to_vec())),
        );
    }
    fields.insert(b"info".to_vec(), info_raw.to_vec());
    if let Value::Dict(root) = root {
        for key in [
            b"creation date".as_slice(),
            b"encoding".as_slice(),
            b"piece layers".as_slice(),
        ] {
            if let Some(value) = root.get(key) {
                fields.insert(key.to_vec(), encode(value));
            }
        }
    }
    if !web_seeds.is_empty() {
        let list = Value::List(
            web_seeds
                .iter()
                .map(|url| Value::Bytes(url.as_bytes().to_vec()))
                .collect(),
        );
        fields.insert(b"url-list".to_vec(), encode(&list));
    }

    let mut output = b"d".to_vec();
    for (key, value_bytes) in fields {
        output.extend(encode(&Value::Bytes(key)));
        output.extend_from_slice(&value_bytes);
    }
    output.push(b'e');
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bencode::{self, BencodeValue},
        build_v1_single_file_torrent,
    };

    #[test]
    fn dht_state_is_isolated_and_rejects_aliased_persistence_files() {
        let root = tempfile::tempdir().unwrap();
        let configured = root.path().join("dht.json");
        fs::write(&configured, b"existing unrelated file").unwrap();
        let state = prepare_dht_persistence(&configured).unwrap();
        assert_eq!(state, root.path().join("dht-state/dht.json"));
        let temporary = state.with_file_name(format!("dht.json.tmp.{}", std::process::id()));
        fs::hard_link(&configured, &temporary).unwrap();
        assert!(prepare_dht_persistence(&configured).is_err());
        assert_eq!(fs::read(configured).unwrap(), b"existing unrelated file");
    }

    #[cfg(windows)]
    #[test]
    fn verbatim_disk_path_rejects_components_that_could_replace_the_drive() {
        assert_eq!(
            strip_verbatim_disk_prefix(Path::new(r"\\?\E:\folder\download")).unwrap(),
            Path::new(r"E:\folder\download"),
        );
        for malformed in [
            r"\\?\E:\folder\C:\other",
            r"\\?\E:\folder\/C:/other",
            r"\\?\E:\folder\..\other",
        ] {
            assert!(strip_verbatim_disk_prefix(Path::new(malformed)).is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cached_private_magnet_clears_preview_peers_and_resolution_checks_claims() {
        let root = tempfile::tempdir().unwrap();
        let manager = TorrentManager::new(TorrentManagerConfig {
            default_save_dir: root.path().to_owned(),
            enable_dht: false,
            enable_trackers: false,
            listen_port_range: None,
            ..Default::default()
        })
        .await
        .unwrap();
        let first = build_v1_single_file_torrent("file.bin", b"public", 16384).unwrap();
        let private = build_v1_single_file_torrent("file.bin", b"private", 16384).unwrap();
        let BencodeValue::Dict(mut root_dict) = bencode::decode(&private).unwrap() else {
            panic!()
        };
        let Some(BencodeValue::Dict(info)) = root_dict.get_mut(b"info".as_slice()) else {
            panic!()
        };
        info.insert(b"private".to_vec(), BencodeValue::Int(1));
        let private = Bytes::from(bencode::encode(&BencodeValue::Dict(root_dict)));
        let hash = parse_torrent_bytes(&private, root.path())
            .unwrap()
            .info_hash_v1
            .unwrap();
        let magnet = format!("magnet:?xt=urn:btih:{}", hex::encode(hash));
        let paused = TorrentAddOptions {
            start_paused: true,
            ..Default::default()
        };
        let first_id = manager
            .add_torrent_bytes(&first, paused.clone())
            .await
            .unwrap();
        let id = manager.add_magnet(&magnet, paused.clone()).await.unwrap();
        let entry = manager.inner.entry(&id).unwrap();
        let result = manager
            .inner
            .session
            .add_torrent(
                AddTorrent::from_bytes(private.clone()),
                Some(AddTorrentOptions {
                    list_only: true,
                    ..Default::default()
                }),
            )
            .await
            .unwrap();
        assert!(matches!(
            manager.inner.finish_resolution(&entry, resolved_magnet(result).unwrap(), &[]).await,
            Err(TorrentError::InvalidState(message)) if message.contains("already claimed"),
        ));
        manager.remove(&first_id, true).await.unwrap();
        manager.remove(&id, false).await.unwrap();
        let id = manager
            .add_pre_resolved_torrent(
                magnet,
                private,
                TorrentAddOptions {
                    initial_peers: vec!["192.0.2.1:6881".parse().unwrap()],
                    ..paused
                },
            )
            .await
            .unwrap();
        let entry = manager.inner.entry(&id).unwrap();
        assert!(entry.state.lock().unwrap().options.initial_peers.is_empty());
        assert_eq!(manager.peer_summary(&id).unwrap().seen, 0);
        manager.shutdown().await;
    }

    #[test]
    fn file_priority_ordering_places_maximum_before_high_before_normal_and_excludes_skip() {
        let manifest = crate::build_v1_multi_file_torrent(
            "pack",
            &[
                ("a.bin", &b"aaaa"[..]),
                ("b.bin", &b"bbbb"[..]),
                ("c.bin", &b"cccc"[..]),
                ("d.bin", &b"dddd"[..]),
            ],
            4,
        )
        .unwrap();
        let meta = parse_torrent_bytes(&manifest, Path::new("")).unwrap();
        let mut options = TorrentAddOptions {
            file_priorities: HashMap::from([
                (0, FilePriority::Normal),
                (1, FilePriority::Skip),
                (2, FilePriority::High),
                (3, FilePriority::Maximum),
            ]),
            ..Default::default()
        };
        normalize_initial_priorities(&meta, &mut options).unwrap();
        assert_eq!(options.selected_file_indices, Some(vec![0, 2, 3]));
        assert_eq!(compute_file_priority_order(&meta, &options), vec![3, 2, 0]);
    }

    #[test]
    fn seed_cap_and_seeding_limits_evaluate_cleanly() {
        assert!(!should_stop_seeding_for_seed_cap(None, Some(2)));
        assert!(!should_stop_seeding_for_seed_cap(Some(5), None));
        assert!(!should_stop_seeding_for_seed_cap(Some(0), Some(0)));
        assert!(!should_stop_seeding_for_seed_cap(Some(5), Some(0)));
        assert_eq!(normalize_max_other_seeds(Some(0)), None);
        assert_eq!(normalize_max_other_seeds(Some(3)), Some(3));
        assert!(!should_stop_seeding_for_seed_cap(Some(1), Some(2)));
        assert!(should_stop_seeding_for_seed_cap(Some(2), Some(2)));
        assert!(should_stop_seeding_for_seed_cap(Some(4), Some(2)));
    }
}
