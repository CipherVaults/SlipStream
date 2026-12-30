use crate::{
    media_store::{
        checkpoint_path, owned_checkpoint, public_media_url, MediaState, MediaStore, StoredJob,
        REFRESH_MEDIA_LINK,
    },
    paths::{canonical_directory, confined_target, ensure_safe_tree, invalid},
    tools::{default_managed_bin_dir, discover_media_toolchain_cached, ToolchainCache},
};
use chrono::Utc;
use slipstream_media::{
    autoupdate::HelperStore, gallery::download_gallery, stream_downloader::MediaTransferControl,
    DownloadOptions, DownloadOutcome, DownloadProgress, MediaPipeline, MediaProgressEvent,
    MediaToolchain, SubtitlesOnlyOptions, ThumbnailDownloadOptions,
};
use slipstream_protocol::{
    safe_join_under, sanitize_filename, sanitize_title_to_filename, validate_http_url,
    AddMediaDownloadRequest, AppSettings, MediaPhase, TransferKind, TransferSnapshot,
    TransferStatus, UI_SEGMENT_COUNT,
};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch, Mutex as AsyncMutex},
    task::JoinHandle,
};
use uuid::Uuid;

pub(crate) type ScanRequest = (PathBuf, Vec<String>);

pub(crate) enum MediaJobEvent {
    QueueChanged(Option<String>),
    Finished {
        transfer_id: String,
        playlist_id: Option<String>,
    },
}

pub(crate) struct PlaylistJobMeta {
    pub id: String,
    pub title: String,
    pub index: Option<u32>,
    pub total: Option<u32>,
}

pub(crate) struct MediaJobRunOptions {
    pub settings: AppSettings,
    pub resource_dir: Option<PathBuf>,
    pub toolchain_cache: Arc<ToolchainCache>,
    pub download: DownloadOptions,
    pub site_rule_headers: HashMap<String, String>,
    pub speed_limit_bps: Option<u64>,
    pub scans: mpsc::Sender<ScanRequest>,
    pub media_finished: mpsc::UnboundedSender<MediaJobEvent>,
}

pub(crate) struct MediaJob {
    state: Arc<MediaJobState>,
    run: AsyncMutex<Option<MediaRun>>,
}

pub(crate) struct MediaJobState {
    request: Mutex<(AddMediaDownloadRequest, bool)>,
    directory: PathBuf,
    store: Option<Arc<MediaStore>>,
    data: Mutex<MediaData>,
    speed_limit: watch::Sender<Option<u64>>,
}

struct MediaData {
    snapshot: TransferSnapshot,
    outputs: Vec<String>,
    playlist: PlaylistProgress,
    stream_resume: Option<PathBuf>,
    active_stage_dir: Option<PathBuf>,
    // The coordinator owns the snapshot position and total for each child job.
    coordinated_entry: bool,
    last_saved: Instant,
}

impl MediaData {
    fn saved(&self) -> MediaState {
        MediaState {
            snapshot: self.snapshot.clone(),
            outputs: self.outputs.clone(),
            stream_resume: self.stream_resume.clone(),
            coordinated_entry: self.coordinated_entry,
        }
    }
}

#[derive(Default)]
struct PlaylistProgress {
    index: Option<u32>,
    count: Option<u32>,
    items_seen: u32,
    completed_bytes: u64,
    parts: HashMap<Option<String>, DownloadProgress>,
}

impl PlaylistProgress {
    fn observe(
        &mut self,
        index: u32,
        count: Option<u32>,
        format_id: Option<String>,
        mut progress: DownloadProgress,
    ) -> (DownloadProgress, Option<f32>) {
        if self.index != Some(index) {
            for part in self.parts.drain().map(|(_, part)| part) {
                self.completed_bytes = self.completed_bytes.saturating_add(part.downloaded_bytes);
            }
            self.index = Some(index);
            self.items_seen = self.items_seen.saturating_add(1);
        }
        self.count = self.count.or(count);
        let part = self.parts.entry(format_id).or_default();
        progress.downloaded_bytes = progress.downloaded_bytes.max(part.downloaded_bytes);
        *part = progress.clone();
        // Reserve half of the remaining item progress for streams that have
        // yet to report (typically the audio paired with a video-only format).
        let remaining = 0.5_f64.powi(self.parts.len().saturating_sub(1).min(32) as i32);
        let stream_fraction = f64::from(progress.percent().unwrap_or(0.0)) / 100.0;
        let item_fraction = 1.0 - remaining + remaining * 0.5 * stream_fraction;
        let downloaded = self
            .parts
            .values()
            .fold(0u64, |sum, part| sum.saturating_add(part.downloaded_bytes));
        let total = self.parts.values().try_fold(0u64, |sum, part| {
            Some(sum.saturating_add(part.total_bytes?.max(part.downloaded_bytes)))
        });
        let percent = self.count.map(|count| {
            let fraction = (f64::from(self.items_seen - 1) + item_fraction)
                / f64::from(count.max(self.items_seen));
            // The UI rounds to a whole percent. Only publishing sets 100%.
            (100.0 * fraction.min(0.99)) as f32
        });
        progress.downloaded_bytes = self.completed_bytes.saturating_add(downloaded);
        progress.total_bytes = total.map(|total| self.completed_bytes.saturating_add(total));
        (progress, percent)
    }
}

struct MediaRun {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl MediaJob {
    pub(crate) fn new(
        mut request: AddMediaDownloadRequest,
        directory: PathBuf,
        playlist: Option<PlaylistJobMeta>,
    ) -> Result<Self, String> {
        let url = validate_http_url(&request.url).map_err(|error| error.to_string())?;
        if let Some(format_id) = request.format_id.as_deref() {
            slipstream_media::args::validate_format_id(format_id)
                .map_err(|error| error.to_string())?;
        }
        let mode = request
            .mode
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(m) = mode {
            if !matches!(m, "subtitles_only" | "thumbnail_only") {
                return Err(format!("Unsupported media download mode '{m}'"));
            }
        }
        request.mode = mode.map(str::to_owned);
        request.save_dir = Some(directory.to_string_lossy().into_owned());
        let filename = request
            .filename
            .as_deref()
            .map(sanitize_filename)
            .transpose()
            .map_err(|error| error.to_string())?;
        request.filename.clone_from(&filename);
        let mut format_tags = Vec::new();
        match request.mode.as_deref() {
            Some("subtitles_only") => format_tags.push("Subtitles".into()),
            Some("thumbnail_only") => format_tags.push("Thumbnail".into()),
            _ => {}
        }
        if let Some(format_id) = request
            .format_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            format_tags.push(format_id.to_owned());
        }
        if let Some(preset) = request.audio_only_preset {
            format_tags.push(format!("{preset:?}"));
        }
        if let Some(container) = request.target_container {
            format_tags.push(format!("{container:?}").to_uppercase());
        }
        if request.lossless_remux {
            format_tags.push("Lossless".into());
        }
        if request.normalize_audio {
            format_tags.push("Normalized".into());
        }
        let default_label = match request.mode.as_deref() {
            Some("subtitles_only") => "Subtitles download",
            Some("thumbnail_only") => "Thumbnail download",
            _ => "Media download",
        };
        let protocol_label = match request.mode.as_deref() {
            Some("subtitles_only") => "Subtitles",
            Some("thumbnail_only") => "Thumbnail",
            _ => "yt-dlp",
        };
        let now = Utc::now();
        let coordinated_entry = playlist.as_ref().is_some_and(|meta| meta.index.is_some());
        let snapshot = TransferSnapshot {
            id: Uuid::new_v4().to_string(),
            kind: TransferKind::Media,
            status: if request.start_paused {
                TransferStatus::Paused
            } else {
                TransferStatus::Queued
            },
            filename: filename.unwrap_or_else(|| default_label.into()),
            source_url: public_media_url(&request.url),
            source_domain: url.host_str().unwrap_or_default().to_owned(),
            save_dir: directory.to_string_lossy().into_owned(),
            total_bytes: None,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_speed_bps: 0,
            upload_speed_bps: 0,
            eta_seconds: None,
            active_connections: 0,
            max_connections: 0,
            active_peers: 0,
            seed_count: None,
            protocol_label: protocol_label.into(),
            format_tags,
            media_phase: None,
            ui_segments: [0.0; UI_SEGMENT_COUNT],
            segments: Vec::new(),
            sha256_verified: None,
            output_superseded: false,
            resumable: false,
            queue_id: "default".into(),
            error_message: None,
            completion_notice: None,
            playlist_id: playlist.as_ref().map(|meta| meta.id.clone()),
            playlist_title: playlist.as_ref().map(|meta| meta.title.clone()),
            playlist_paused: None,
            playlist_index: playlist.as_ref().and_then(|meta| meta.index),
            playlist_total: playlist.and_then(|meta| meta.total),
            speed_limit_bps: None,
            connect_rtt_ms: None,
            connection: None,
            description: None,
            category_id: None,
            tags: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        Ok(Self {
            state: Arc::new(MediaJobState {
                request: Mutex::new((request, false)),
                directory,
                store: None,
                data: Mutex::new(MediaData {
                    snapshot,
                    outputs: Vec::new(),
                    playlist: PlaylistProgress::default(),
                    stream_resume: None,
                    active_stage_dir: None,
                    coordinated_entry,
                    last_saved: Instant::now(),
                }),
                speed_limit: watch::channel(None).0,
            }),
            run: AsyncMutex::new(None),
        })
    }

    pub(crate) fn with_store(mut self, store: Arc<MediaStore>) -> Self {
        Arc::get_mut(&mut self.state)
            .expect("new media job state is unique")
            .store = Some(store);
        self
    }

    pub(crate) fn restore(job: StoredJob, store: Arc<MediaStore>) -> Self {
        let MediaState {
            snapshot,
            outputs,
            stream_resume,
            coordinated_entry,
        } = job.state;
        let directory = PathBuf::from(&snapshot.save_dir);
        let speed_limit = watch::channel(snapshot.speed_limit_bps).0;
        Self {
            state: Arc::new(MediaJobState {
                request: Mutex::new((job.request, job.needs_refresh)),
                directory,
                store: Some(store),
                data: Mutex::new(MediaData {
                    snapshot,
                    outputs,
                    playlist: PlaylistProgress::default(),
                    stream_resume,
                    active_stage_dir: None,
                    coordinated_entry,
                    last_saved: Instant::now(),
                }),
                speed_limit,
            }),
            run: AsyncMutex::new(None),
        }
    }

    pub(crate) fn preview_candidate_path(&self) -> Option<PathBuf> {
        let data = self.state.data.lock().unwrap();
        let candidates = [data.active_stage_dir.clone(), data.stream_resume.clone()];
        drop(data);
        let mut best: Option<(u64, PathBuf)> = None;
        for dir in candidates.into_iter().flatten() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if !meta.file_type().is_file() {
                    continue;
                }
                let size = meta.len();
                if best.as_ref().is_none_or(|(best_size, _)| size > *best_size) {
                    best = Some((size, path));
                }
            }
        }
        best.map(|(_, path)| path)
    }

    pub(crate) async fn start(self: &Arc<Self>, options: MediaJobRunOptions) -> Result<(), String> {
        self.ensure_link_ready()?;
        let request = self.request();
        let mut run = self.run.lock().await;
        {
            let mut data = self.data.lock().unwrap();
            let coordinated_entry = data.coordinated_entry;
            let MediaData {
                snapshot, playlist, ..
            } = &mut *data;
            MediaJobState::ensure_can_start(snapshot.status)?;
            let previous = snapshot.clone();
            snapshot.status = TransferStatus::Probing;
            snapshot.media_phase = Some(MediaPhase::Probing);
            if !snapshot.resumable {
                snapshot.downloaded_bytes = 0;
                snapshot.total_bytes = None;
                snapshot.ui_segments.fill(0.0);
            }
            snapshot.error_message = None;
            snapshot.completion_notice = None;
            snapshot.updated_at = Utc::now();
            if request.download_playlist && !coordinated_entry {
                snapshot.playlist_index = None;
            }
            *playlist = PlaylistProgress::default();
            self.persist_transition(&mut data, previous)?;
        }
        if let Some(previous) = run.as_mut() {
            let _ = (&mut previous.task).await;
        }
        self.set_speed_limit(options.speed_limit_bps);
        let (stop, stopped) = watch::channel(false);
        let job = self.state.clone();
        let task = tokio::spawn(async move { job.download(options, stopped).await });
        *run = Some(MediaRun { stop, task });
        Ok(())
    }

    pub(crate) async fn stop(&self, status: TransferStatus) -> Result<(), String> {
        self.stop_with(status, status == TransferStatus::Canceled)
            .await
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        if matches!(
            self.status(),
            TransferStatus::Active | TransferStatus::Probing | TransferStatus::Remuxing
        ) {
            self.stop_with(TransferStatus::Paused, true).await
        } else {
            self.persist(&mut self.data.lock().unwrap())
        }
    }

    async fn stop_with(&self, status: TransferStatus, allow_finished: bool) -> Result<(), String> {
        let mut run = self.run.lock().await;
        if let Some(current) = run.as_mut() {
            current.stop.send_replace(true);
            let outcome = (&mut current.task).await;
            *run = None;
            outcome.map_err(|error| error.to_string())?;
        }
        let mut data = self.data.lock().unwrap();
        let checkpoint = if status == TransferStatus::Canceled {
            data.stream_resume.take()
        } else {
            None
        };
        let snapshot = &mut data.snapshot;
        if matches!(
            snapshot.status,
            TransferStatus::Completed | TransferStatus::Canceled
        ) {
            if !allow_finished {
                return Err("transfer has already finished".into());
            }
        } else {
            snapshot.status = status;
            snapshot.media_phase = None;
            if status == TransferStatus::Canceled {
                snapshot.resumable = false;
            }
            snapshot.download_speed_bps = 0;
            snapshot.eta_seconds = None;
            snapshot.active_connections = 0;
            snapshot.updated_at = Utc::now();
        }
        let result = self.persist(&mut data);
        if let Some(path) = checkpoint {
            self.clean_checkpoint(&data.snapshot.id, path);
        }
        result
    }
}

impl std::ops::Deref for MediaJob {
    type Target = MediaJobState;

    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl MediaJobState {
    pub(crate) fn snapshot(&self) -> TransferSnapshot {
        self.data.lock().unwrap().snapshot.clone()
    }

    pub(crate) fn outputs(&self) -> Vec<String> {
        self.data.lock().unwrap().outputs.clone()
    }

    pub(crate) fn record(&self) -> (AddMediaDownloadRequest, MediaState) {
        (self.request(), self.data.lock().unwrap().saved())
    }

    pub(crate) fn request(&self) -> AddMediaDownloadRequest {
        self.request.lock().unwrap().0.clone()
    }

    pub(crate) fn clear_ephemeral_cookies_file(&self, data_dir: &Path) -> Option<String> {
        let mut req_guard = self.request.lock().unwrap();
        let path = req_guard.0.cookies_file.as_deref()?;
        if !crate::grabber::is_ephemeral_grabber_cookie_file(data_dir, Path::new(path)) {
            return None;
        }
        let removed = req_guard.0.cookies_file.take();
        let updated_request = req_guard.0.clone();
        drop(req_guard);
        if let Some(store) = &self.store {
            let state = self.data.lock().unwrap().saved();
            if let Err(error) = store.refresh(&updated_request, &state) {
                tracing::warn!(%error, "could not persist cleared ephemeral cookie path");
            }
        }
        removed
    }

    pub(crate) fn ensure_link_ready(&self) -> Result<(), String> {
        if self.request.lock().unwrap().1 {
            Err(REFRESH_MEDIA_LINK.into())
        } else {
            Ok(())
        }
    }

    pub(crate) fn refresh_link(
        &self,
        url: url::Url,
        headers: HashMap<String, String>,
    ) -> Result<(), String> {
        let mut request = self.request.lock().unwrap();
        let mut data = self.data.lock().unwrap();
        Self::ensure_can_start(data.snapshot.status)?;
        let mut updated = request.0.clone();
        updated.url = url.as_str().into();
        updated.headers = headers;
        let mut state = data.saved();
        state.snapshot.source_url = public_media_url(&updated.url);
        state.snapshot.source_domain = url.host_str().unwrap_or_default().into();
        state.snapshot.error_message = None;
        state.snapshot.updated_at = Utc::now();
        if let Some(store) = &self.store {
            store
                .refresh(&updated, &state)
                .map_err(|error| error.to_string())?;
        }
        *request = (updated, false);
        data.snapshot = state.snapshot;
        Ok(())
    }

    fn persist(&self, data: &mut MediaData) -> Result<(), String> {
        if let Some(store) = &self.store {
            store
                .update_state(&data.saved())
                .map_err(|error| error.to_string())?;
        }
        data.last_saved = Instant::now();
        Ok(())
    }

    fn persist_event(&self, data: &mut MediaData) {
        if let Err(error) = self.persist(data) {
            tracing::warn!(%error, "could not save media state");
        }
    }

    pub(crate) fn status(&self) -> TransferStatus {
        self.data.lock().unwrap().snapshot.status
    }

    fn ensure_can_start(status: TransferStatus) -> Result<(), String> {
        if matches!(
            status,
            TransferStatus::Queued | TransferStatus::Paused | TransferStatus::Failed
        ) {
            Ok(())
        } else {
            Err("media transfer must be queued, paused, or failed to start".into())
        }
    }

    pub(crate) fn queue_for_start(&self) -> Result<(), String> {
        let mut data = self.data.lock().unwrap();
        let snapshot = &mut data.snapshot;
        Self::ensure_can_start(snapshot.status)?;
        let previous = snapshot.clone();
        snapshot.status = TransferStatus::Queued;
        snapshot.media_phase = None;
        snapshot.error_message = None;
        snapshot.updated_at = Utc::now();
        self.persist_transition(&mut data, previous)
    }

    pub(crate) fn fail_queued_start(&self, error: String) {
        let mut data = self.data.lock().unwrap();
        data.snapshot.status = TransferStatus::Failed;
        data.snapshot.media_phase = None;
        data.snapshot.error_message = Some(error);
        data.snapshot.updated_at = Utc::now();
        self.persist_event(&mut data);
    }

    pub(crate) fn set_speed_limit(&self, rate: Option<u64>) {
        self.speed_limit.send_replace(rate);
        let mut data = self.data.lock().unwrap();
        if data.snapshot.speed_limit_bps != rate {
            data.snapshot.speed_limit_bps = rate;
            self.persist_event(&mut data);
        }
    }

    fn clean_checkpoint(&self, id: &str, path: PathBuf) {
        if owned_checkpoint(&self.directory, id, &path) {
            drop(StagingDir(path));
        }
    }

    fn persist_transition(
        &self,
        data: &mut MediaData,
        previous: TransferSnapshot,
    ) -> Result<(), String> {
        self.persist(data).inspect_err(|_| data.snapshot = previous)
    }

    async fn download(&self, options: MediaJobRunOptions, mut stopped: watch::Receiver<bool>) {
        let MediaJobRunOptions {
            settings,
            resource_dir,
            toolchain_cache,
            download,
            site_rule_headers,
            speed_limit_bps: _,
            scans,
            media_finished,
        } = options;
        let (tx, mut rx) = mpsc::channel(16);
        let result = {
            let operation = self.stage_download(
                &toolchain_cache,
                settings,
                resource_dir,
                download,
                site_rule_headers,
                tx,
            );
            tokio::pin!(operation);
            loop {
                tokio::select! {
                    biased;
                    _ = stopped.changed() => return,
                    result = &mut operation => break result,
                    Some(event) = rx.recv() => self.progress(event),
                }
            }
        };
        while let Ok(event) = rx.try_recv() {
            self.progress(event);
        }
        // Publishing is a separate phase that completes before a pause/cancel
        // can return, so every output is accounted for even if stopping races it.
        let (result, completion_notice) = match result {
            Ok((
                stage,
                DownloadOutcome {
                    paths,
                    completion_notice,
                },
            )) => {
                self.progress(MediaProgressEvent::Phase(MediaPhase::Verifying));
                let directory = self.directory.clone();
                let result = tokio::task::spawn_blocking(move || {
                    publish(
                        &directory,
                        stage,
                        &paths,
                        slipstream_media::motw::publish_staged_file,
                    )
                })
                .await
                .unwrap_or_else(|error| (Vec::new(), Err(io::Error::other(error))));
                (result, completion_notice)
            }
            Err(message) => ((Vec::new(), Err(io::Error::other(message))), None),
        };
        let (paths, outcome) = result;
        let mut data = self.data.lock().unwrap();
        data.outputs.extend(paths.iter().cloned());
        let checkpoint = if outcome.is_ok() {
            data.stream_resume.take()
        } else {
            None
        };
        let snapshot = &mut data.snapshot;
        snapshot.download_speed_bps = 0;
        snapshot.eta_seconds = None;
        snapshot.active_connections = 0;
        snapshot.updated_at = Utc::now();
        match outcome {
            Ok(bytes) => {
                snapshot.status = TransferStatus::Completed;
                snapshot.media_phase = Some(MediaPhase::Completed);
                snapshot.resumable = false;
                snapshot.completion_notice = completion_notice;
                match paths.as_slice() {
                    [first] => snapshot.filename.clone_from(first),
                    files => {
                        snapshot.filename = format!("{} ({} files)", snapshot.filename, files.len())
                    }
                }
                snapshot.downloaded_bytes = bytes;
                snapshot.total_bytes = Some(bytes);
                snapshot.ui_segments.fill(1.0);
                if let Err(error) = scans.try_send((self.directory.clone(), paths)) {
                    tracing::debug!(%error, "could not enqueue media Defender scan");
                }
            }
            Err(error) => {
                snapshot.status = TransferStatus::Failed;
                snapshot.media_phase = None;
                snapshot.error_message = Some(error.to_string());
            }
        }
        let transfer_id = snapshot.id.clone();
        let playlist_id = snapshot.playlist_id.clone();
        self.persist_event(&mut data);
        if let Some(path) = checkpoint {
            self.clean_checkpoint(&transfer_id, path);
        }
        let _ = media_finished.send(MediaJobEvent::Finished {
            transfer_id,
            playlist_id,
        });
    }

    async fn stage_download(
        &self,
        toolchain_cache: &ToolchainCache,
        settings: AppSettings,
        resource_dir: Option<PathBuf>,
        mut options: DownloadOptions,
        site_rule_headers: HashMap<String, String>,
        progress: mpsc::Sender<MediaProgressEvent>,
    ) -> Result<(StagingDir, DownloadOutcome), String> {
        let mut request = self.request();
        for (name, value) in site_rule_headers {
            if !request
                .headers
                .keys()
                .any(|existing| existing.eq_ignore_ascii_case(&name))
            {
                request.headers.insert(name, value);
            }
        }
        let store = media_helper_store()?;
        if settings.media_power.auto_update_helpers {
            if let Some(store) = &store {
                store.check_in_background_with_policy(
                    slipstream_media::autoupdate::HelperKind::YtDlp,
                    settings.defer_helper_updates_on_metered,
                );
            }
        }
        if let Some(cache_dir) = options.cache_dir.take() {
            options.cache_dir = Some(
                tokio::task::spawn_blocking(move || ensure_safe_tree(&cache_dir))
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string())?,
            );
        }
        canonical_directory(&self.directory).map_err(|error| error.to_string())?;
        let path = self
            .directory
            .join(format!(".slipstream-media-{}", Uuid::new_v4()));
        fs::create_dir(&path).map_err(|error| error.to_string())?;
        self.data.lock().unwrap().active_stage_dir = Some(path.clone());
        let stage = StagingDir(path);
        if request.gallery {
            options.gallery_flat = true;
            let paths = download_gallery(
                &request.url,
                &stage.0,
                &options,
                &settings,
                store.as_ref(),
                Some(&progress),
            )
            .await
            .map_err(media_error_message)?;
            return Ok((
                stage,
                DownloadOutcome {
                    paths,
                    completion_notice: None,
                },
            ));
        }
        let tools =
            match discover_media_toolchain_cached(toolchain_cache, settings.clone(), resource_dir)
                .await
            {
                Ok(tools) => tools.with_helper_settings(&settings, store),
                Err(error) => {
                    let Some(store) = store.filter(|_| {
                        settings.ffmpeg_path.is_none() && settings.ytdlp_path.is_none()
                    }) else {
                        return Err(error);
                    };
                    MediaToolchain::discover_managed(settings, store)
                        .await
                        .map_err(|managed| format!("{error}. {managed}"))?
                }
            };
        if !request.download_playlist && request.playlist_items.is_none() {
            options.stream_resume_dir = Some(self.stream_resume_dir()?);
        }
        options.stream_control = Some(MediaTransferControl {
            speed_limit: self.speed_limit.subscribe(),
        });
        request.save_dir = Some(stage.0.to_string_lossy().into_owned());
        let pipeline = MediaPipeline::new(tools, &stage.0).create_save_dir(false);
        match request.mode.as_deref() {
            Some("subtitles_only") => {
                let sub_opts = SubtitlesOnlyOptions {
                    preferred_lang: request.embed_subtitles_langs.first().cloned(),
                    original_lang: request.audio_language.clone(),
                    playlist: options.playlist
                        || request.download_playlist
                        || request.playlist_items.is_some(),
                    playlist_items: request.playlist_items.clone(),
                    deduplicate: true,
                    headers: request.headers.clone(),
                    cache_dir: options.cache_dir.clone(),
                    proxy: options.proxy.clone(),
                    cookies_from_browser: options.cookies_from_browser.clone(),
                    cookies_file: options.cookies_file.clone(),
                    skip_download_mark: options.skip_download_mark,
                };
                let sub_outcome = pipeline
                    .download_subtitles_only(
                        &request.url,
                        Some(&stage.0),
                        &sub_opts,
                        Some(&progress),
                    )
                    .await
                    .map_err(media_error_message)?;
                let notice = if sub_outcome.paths.len() > 1 {
                    Some(format!(
                        "Downloaded {} subtitle files ({})",
                        sub_outcome.paths.len(),
                        sub_outcome.language
                    ))
                } else {
                    Some(format!("Subtitles downloaded ({})", sub_outcome.language))
                };
                Ok((
                    stage,
                    DownloadOutcome {
                        paths: sub_outcome.paths,
                        completion_notice: notice,
                    },
                ))
            }
            Some("thumbnail_only") => {
                let thumb_opts = ThumbnailDownloadOptions {
                    pre_probe: options.pre_probe.clone(),
                    filename_stem: request.filename.clone(),
                    headers: request.headers.clone(),
                    cache_dir: options.cache_dir.clone(),
                    proxy: options.proxy.clone(),
                    cookies_from_browser: options.cookies_from_browser.clone(),
                    cookies_file: options.cookies_file.clone(),
                    skip_download_mark: options.skip_download_mark,
                };
                let thumb_outcome = pipeline
                    .download_thumbnail_only(&request.url, Some(&stage.0), &thumb_opts)
                    .await
                    .map_err(media_error_message)?;
                Ok((
                    stage,
                    DownloadOutcome {
                        paths: vec![thumb_outcome.path],
                        completion_notice: Some(format!(
                            "Thumbnail downloaded ({})",
                            thumb_outcome.extension.to_ascii_uppercase()
                        )),
                    },
                ))
            }
            _ => {
                let outcome = pipeline
                    .download_with_summary(&request, &options, Some(&progress))
                    .await
                    .map_err(media_error_message)?;
                Ok((stage, outcome))
            }
        }
    }

    fn stream_resume_dir(&self) -> Result<PathBuf, String> {
        let mut data = self.data.lock().unwrap();
        let id = &data.snapshot.id;
        if let Some(path) = &data.stream_resume {
            if !owned_checkpoint(&self.directory, id, path) {
                return Err(
                    "The media checkpoint directory changed. Move the download to a safe folder."
                        .into(),
                );
            }
            return Ok(path.clone());
        }
        let path = checkpoint_path(&self.directory, id);
        fs::create_dir(&path).map_err(|error| error.to_string())?;
        data.stream_resume = Some(path.clone());
        if let Err(error) = self.persist(&mut data) {
            data.stream_resume = None;
            drop(StagingDir(path));
            return Err(error);
        }
        Ok(path)
    }
    fn progress(&self, event: MediaProgressEvent) {
        let request = self.request.lock().unwrap();
        let request = &request.0;
        let mut data = self.data.lock().unwrap();
        let coordinated_entry = data.coordinated_entry;
        let MediaData {
            snapshot, playlist, ..
        } = &mut *data;
        let previous = (
            snapshot.media_phase,
            snapshot.playlist_index,
            snapshot.resumable,
        );
        match event {
            MediaProgressEvent::Probing => {
                snapshot.status = TransferStatus::Probing;
                snapshot.media_phase = Some(MediaPhase::Probing);
            }
            MediaProgressEvent::Phase(phase) => {
                snapshot.status = match phase {
                    MediaPhase::Probing | MediaPhase::Connecting => TransferStatus::Probing,
                    MediaPhase::Merging | MediaPhase::Verifying => TransferStatus::Remuxing,
                    MediaPhase::Completed => return,
                    _ => TransferStatus::Active,
                };
                snapshot.media_phase = Some(phase);
                snapshot.download_speed_bps = 0;
                snapshot.eta_seconds = None;
                snapshot.active_connections = 0;
            }
            MediaProgressEvent::Probed {
                title,
                is_playlist,
                playlist_count,
            } => {
                snapshot.status = TransferStatus::Active;
                if (is_playlist && !coordinated_entry) || request.filename.is_none() {
                    if let Ok(name) = sanitize_title_to_filename(&title, "txt") {
                        snapshot.filename = name.strip_suffix(".txt").unwrap_or(&name).to_owned();
                    }
                }
                playlist.count = if is_playlist {
                    playlist_count.filter(|&count| count > 0)
                } else {
                    Some(1)
                };
                if is_playlist && !coordinated_entry {
                    snapshot.playlist_total = playlist.count;
                }
            }
            MediaProgressEvent::Downloading(progress) => {
                update_download(snapshot, &progress, progress.percent().map(|p| p * 0.5));
            }
            MediaProgressEvent::DirectDownloading(progress) => {
                snapshot.resumable = !request.gallery;
                snapshot.protocol_label = "HTTP".into();
                update_download(snapshot, &progress, progress.percent().map(|p| p * 0.95));
            }
            MediaProgressEvent::PlaylistDownloading {
                progress,
                playlist_index,
                playlist_count,
                format_id,
            } => {
                let (progress, percent) =
                    playlist.observe(playlist_index, playlist_count, format_id, progress);
                if !coordinated_entry
                    && (request.download_playlist
                        || request.playlist_items.is_some()
                        || snapshot.playlist_total.is_some())
                {
                    snapshot.playlist_index = playlist.index;
                    snapshot.playlist_total = playlist.count;
                }
                update_download(snapshot, &progress, percent);
            }
            MediaProgressEvent::Remuxing(_) => {
                snapshot.status = TransferStatus::Remuxing;
                snapshot.media_phase = Some(MediaPhase::Merging);
                snapshot.download_speed_bps = 0;
                snapshot.eta_seconds = None;
                snapshot.active_connections = 0;
            }
            MediaProgressEvent::Completed { .. } | MediaProgressEvent::Failed { .. } => return,
        }
        snapshot.updated_at = Utc::now();
        if previous
            != (
                snapshot.media_phase,
                snapshot.playlist_index,
                snapshot.resumable,
            )
            || data.last_saved.elapsed() >= Duration::from_secs(2)
        {
            self.persist_event(&mut data);
        }
    }
}

fn media_error_message(error: slipstream_media::MediaError) -> String {
    use slipstream_media::{is_drm_stderr, MediaError, DRM_PROTECTED_MESSAGE};
    match &error {
        MediaError::DrmProtected(message) => {
            if message.trim().is_empty() {
                DRM_PROTECTED_MESSAGE.into()
            } else {
                message.clone()
            }
        }
        MediaError::ToolFailed { stderr, .. } if is_drm_stderr(stderr) => {
            DRM_PROTECTED_MESSAGE.into()
        }
        MediaError::ExpiredStream => REFRESH_MEDIA_LINK.into(),
        MediaError::ToolFailed { stderr, .. }
            if stderr.contains("failed while using private network credentials")
                || ["401", "403", "410", "sign in", "login required"]
                    .iter()
                    .any(|text| stderr.to_ascii_lowercase().contains(text)) =>
        {
            REFRESH_MEDIA_LINK.into()
        }
        MediaError::Stream(_) => {
            "The media stream could not be verified or downloaded. Refresh the link or retry."
                .into()
        }
        _ => error.to_string(),
    }
}

fn update_download(
    snapshot: &mut TransferSnapshot,
    progress: &DownloadProgress,
    percent: Option<f32>,
) {
    snapshot.status = TransferStatus::Active;
    snapshot.media_phase = Some(MediaPhase::Downloading);
    snapshot.downloaded_bytes = if snapshot.resumable {
        snapshot.downloaded_bytes.max(progress.downloaded_bytes)
    } else {
        progress.downloaded_bytes
    };
    snapshot.total_bytes = progress.total_bytes;
    snapshot.download_speed_bps = progress.speed_bps.unwrap_or(0);
    snapshot.eta_seconds = progress.eta_seconds;
    snapshot.active_connections = 1;
    if let Some(percent) = percent {
        let filled = percent / 100.0 * UI_SEGMENT_COUNT as f32;
        for (index, part) in snapshot.ui_segments.iter_mut().enumerate() {
            let fraction = (filled - index as f32).clamp(0.0, 1.0);
            *part = part.max(fraction);
        }
    }
}

pub(crate) fn media_helper_store() -> Result<Option<HelperStore>, String> {
    static STORE: OnceLock<Result<Option<HelperStore>, String>> = OnceLock::new();
    STORE
        .get_or_init(|| {
            default_managed_bin_dir()
                .map(|path| {
                    HelperStore::new(&path.join("versions")).map_err(|error| error.to_string())
                })
                .transpose()
        })
        .clone()
}

struct StagingDir(PathBuf);

impl Drop for StagingDir {
    fn drop(&mut self) {
        let Err(error) = fs::remove_dir_all(&self.0) else {
            return;
        };
        if error.kind() == io::ErrorKind::NotFound {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(%error, "could not clean the media staging directory");
            return;
        };
        let path = self.0.clone();
        runtime.spawn_blocking(move || {
            let mut error = error;
            for _ in 0..4 {
                if error.kind() != io::ErrorKind::PermissionDenied
                    && error.raw_os_error() != Some(32)
                {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
                match fs::remove_dir_all(&path) {
                    Ok(()) => return,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => return,
                    Err(err) => error = err,
                }
            }
            tracing::warn!(%error, "could not clean the media staging directory");
        });
    }
}

fn split_filename_stem_ext(name: &str) -> (&str, Option<&str>) {
    match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => (stem, Some(ext)),
        _ => (name, None),
    }
}

fn numbered_candidate_name(name: &str, counter: u32) -> String {
    let (stem, ext) = split_filename_stem_ext(name);
    let suffix = match ext {
        Some(ext) => format!(" ({counter}).{ext}"),
        None => format!(" ({counter})"),
    };
    const MAX_BYTES: usize = 200;
    let max_stem_bytes = MAX_BYTES.saturating_sub(suffix.len());
    let truncated_stem = if stem.len() <= max_stem_bytes {
        stem
    } else {
        let mut end = max_stem_bytes;
        while end > 0 && !stem.is_char_boundary(end) {
            end -= 1;
        }
        stem[..end].trim_end_matches([' ', '.'])
    };
    let stem = if truncated_stem.is_empty() {
        "download"
    } else {
        truncated_stem
    };
    format!("{stem}{suffix}")
}

fn resolve_publish_target(
    root: &Path,
    name: &str,
    reserved: &mut std::collections::HashSet<String>,
) -> io::Result<(PathBuf, String)> {
    let key = name.to_ascii_lowercase();
    if !reserved.contains(&key) && confined_target(root, name)?.is_none() {
        let target = safe_join_under(root, name).map_err(|error| invalid(error.to_string()))?;
        reserved.insert(key);
        return Ok((target, name.to_owned()));
    }
    for counter in 1..=1000u32 {
        let candidate = numbered_candidate_name(name, counter);
        let validated = slipstream_protocol::validate_safe_filename_component(&candidate)
            .map_err(|error| invalid(error.to_string()))?;
        let candidate_key = validated.to_ascii_lowercase();
        if reserved.contains(&candidate_key) {
            continue;
        }
        if confined_target(root, validated)?.is_none() {
            let target =
                safe_join_under(root, validated).map_err(|error| invalid(error.to_string()))?;
            reserved.insert(candidate_key);
            return Ok((target, validated.to_owned()));
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{name} already exists"),
    ))
}

fn publish(
    root: &Path,
    stage: StagingDir,
    paths: &[PathBuf],
    link: impl Fn(&Path, &Path) -> io::Result<()>,
) -> (Vec<String>, io::Result<u64>) {
    let mut outputs = Vec::with_capacity(paths.len());
    let result = (|| {
        if canonical_directory(root)? != root {
            return Err(invalid("media directory changed during the download"));
        }
        let mut files = Vec::with_capacity(paths.len());
        let mut reserved = std::collections::HashSet::with_capacity(paths.len());
        for path in paths {
            let name = path
                .strip_prefix(&stage.0)
                .ok()
                .and_then(Path::to_str)
                .ok_or_else(|| invalid("media output is outside its staging directory"))?;
            let name = slipstream_protocol::validate_safe_filename_component(name)
                .map_err(|error| invalid(error.to_string()))?;
            let source = confined_target(&stage.0, name)?
                .ok_or_else(|| invalid("media output is missing"))?;
            let metadata = fs::metadata(&source)?;
            if !metadata.is_file() {
                return Err(invalid("media output is not a file"));
            }
            let (target, final_name) = resolve_publish_target(root, name, &mut reserved)?;
            files.push((source, name.to_owned(), target, final_name, metadata.len()));
        }
        let mut size = 0u64;
        for (source, original_name, mut target, mut name, bytes) in files {
            loop {
                match link(&source, &target) {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        (target, name) =
                            resolve_publish_target(root, &original_name, &mut reserved)?;
                    }
                    Err(error) => return Err(error),
                }
            }
            outputs.push(name);
            size = size.saturating_add(bytes);
        }
        Ok(size)
    })();
    (outputs, result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_only_child_keeps_coordinator_position_through_progress() {
        let request = AddMediaDownloadRequest {
            url: "https://example.com/playlist".into(),
            format_id: None,
            audio_only_preset: None,
            target_container: None,
            embed_subtitles_langs: Vec::new(),
            lossless_remux: false,
            normalize_audio: false,
            save_dir: None,
            filename: Some("12 - Video 12".into()),
            playlist_items: Some("12".into()),
            download_playlist: true,
            max_height: None,
            selected_entries: None,
            playlist_folder_name: None,
            headers: HashMap::new(),
            ..AddMediaDownloadRequest::default()
        };
        let job = MediaJob::new(
            request,
            PathBuf::new(),
            Some(PlaylistJobMeta {
                id: "playlist".into(),
                title: "Playlist".into(),
                index: Some(3),
                total: Some(3),
            }),
        )
        .unwrap();
        for event in [
            MediaProgressEvent::Probing,
            MediaProgressEvent::Probed {
                title: "Playlist".into(),
                is_playlist: true,
                playlist_count: Some(1),
            },
            MediaProgressEvent::PlaylistDownloading {
                progress: DownloadProgress::default(),
                playlist_index: 1,
                playlist_count: Some(1),
                format_id: None,
            },
            MediaProgressEvent::Completed { paths: Vec::new() },
        ] {
            job.progress(event);
            let snapshot = job.snapshot();
            assert_eq!(snapshot.playlist_index, Some(3));
            assert_eq!(snapshot.playlist_total, Some(3));
        }
    }

    #[test]
    fn playlist_progress_advances_during_final_items_audio_stream() {
        let mut playlist = PlaylistProgress::default();
        let mut sample = |index, format: &str, downloaded_bytes, total_bytes| {
            let (progress, percent) = playlist.observe(
                index,
                Some(2),
                Some(format.into()),
                DownloadProgress {
                    downloaded_bytes,
                    total_bytes: Some(total_bytes),
                    ..Default::default()
                },
            );
            (progress.downloaded_bytes, percent.unwrap())
        };
        let first = sample(1, "video", 1000, 1000);
        // A child playlist can reuse the original index. Progress uses the
        // global download ordinal and treats the audio as a separate stream.
        let video = sample(2, "video", 1000, 1000);
        let audio_start = sample(2, "audio", 10, 100);
        let audio_end = sample(2, "audio", 100, 100);
        assert_eq!(
            [first.0, video.0, audio_start.0, audio_end.0],
            [1000, 2000, 2010, 2100]
        );
        assert!(first.1 < video.1 && video.1 < audio_start.1 && audio_start.1 < audio_end.1);
        assert!(audio_end.1.round() < 100.0);
    }

    #[test]
    fn single_video_video_and_audio_streams_advance_progress_monotonically() {
        let request = AddMediaDownloadRequest {
            url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into(),
            ..AddMediaDownloadRequest::default()
        };
        let job = MediaJob::new(request, PathBuf::new(), None).unwrap();
        job.progress(MediaProgressEvent::Probing);
        assert_eq!(job.status(), TransferStatus::Probing);
        job.progress(MediaProgressEvent::Probed {
            title: "Single Video".into(),
            is_playlist: false,
            playlist_count: None,
        });
        assert_eq!(job.status(), TransferStatus::Active);
        assert_eq!(job.snapshot().downloaded_bytes, 0);
        job.progress(MediaProgressEvent::Downloading(DownloadProgress::default()));

        let fill_sum = |job: &MediaJob| -> f32 { job.snapshot().ui_segments.iter().sum() };
        let samples = [
            ("137", 500, 1000),
            ("137", 1000, 1000),
            ("140", 10, 100),
            ("140", 100, 100),
        ];
        let mut prev_fill = 0.0_f32;
        let mut prev_percentage = 0.0_f32;
        let mut prev_bytes = 0_u64;
        for (format_id, downloaded_bytes, total_bytes) in samples {
            job.progress(MediaProgressEvent::PlaylistDownloading {
                progress: DownloadProgress {
                    downloaded_bytes,
                    total_bytes: Some(total_bytes),
                    ..Default::default()
                },
                playlist_index: 1,
                playlist_count: Some(1),
                format_id: Some(format_id.into()),
            });
            let snap = job.snapshot();
            let (percentage, label) = crate::view_model::format_transfer_percent(&snap);
            assert!(percentage > prev_percentage && percentage < 99.5);
            assert_ne!(label, "100%");
            let fill = fill_sum(&job);
            assert!(
                fill > prev_fill,
                "progress must advance monotonically: prev={prev_fill}, current={fill}"
            );
            assert!(snap.downloaded_bytes > prev_bytes);
            assert_eq!(snap.playlist_index, None);
            assert_eq!(snap.playlist_total, None);
            prev_fill = fill;
            prev_percentage = percentage;
            prev_bytes = snap.downloaded_bytes;
        }
        assert_eq!(job.snapshot().downloaded_bytes, 1100);
        assert!(prev_fill < UI_SEGMENT_COUNT as f32);
        job.progress(MediaProgressEvent::Remuxing(Default::default()));
        let snap = job.snapshot();
        assert_eq!(snap.status, TransferStatus::Remuxing);
        assert_eq!(
            crate::view_model::format_transfer_percent(&snap).0,
            prev_percentage
        );
    }

    #[test]
    fn publish_auto_numbers_colliding_filenames() {
        let raw_root = std::env::temp_dir().join(format!("slipstream-publish-{}", Uuid::new_v4()));
        fs::create_dir(&raw_root).unwrap();
        let root = canonical_directory(&raw_root).unwrap();

        fs::write(root.join("clip.mp4"), b"original").unwrap();
        fs::write(root.join("clip (1).mp4"), b"first copy").unwrap();

        let stage_dir = root.join(format!(".slipstream-media-{}", Uuid::new_v4()));
        fs::create_dir(&stage_dir).unwrap();
        let staged_file = stage_dir.join("clip.mp4");
        fs::write(&staged_file, b"new download").unwrap();

        let (outputs, result) = publish(
            &root,
            StagingDir(stage_dir),
            &[staged_file],
            |source, target| {
                if target.ends_with("clip (2).mp4") {
                    fs::write(target, b"concurrent download")?;
                }
                fs::hard_link(source, target)
            },
        );
        let bytes = result.unwrap();
        assert_eq!(bytes, b"new download".len() as u64);
        assert_eq!(outputs, vec!["clip (3).mp4".to_owned()]);
        assert_eq!(fs::read(root.join("clip.mp4")).unwrap(), b"original");
        assert_eq!(fs::read(root.join("clip (1).mp4")).unwrap(), b"first copy");
        assert_eq!(
            fs::read(root.join("clip (3).mp4")).unwrap(),
            b"new download"
        );
        assert_eq!(
            fs::read(root.join("clip (2).mp4")).unwrap(),
            b"concurrent download"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn media_error_message_prioritizes_drm_over_auth_refresh() {
        use slipstream_media::{MediaError, DRM_PROTECTED_MESSAGE};
        use std::os::windows::process::ExitStatusExt;
        use std::process::ExitStatus;

        assert_eq!(
            media_error_message(MediaError::DrmProtected(DRM_PROTECTED_MESSAGE.into())),
            DRM_PROTECTED_MESSAGE
        );
        assert_eq!(
            media_error_message(MediaError::DrmProtected(String::new())),
            DRM_PROTECTED_MESSAGE
        );
        let drm_with_403 = MediaError::ToolFailed {
            tool: "yt-dlp",
            status: ExitStatus::from_raw(1),
            stderr: "ERROR: [DRM] HTTP 403 login required: This video is DRM protected".into(),
        };
        assert_eq!(media_error_message(drm_with_403), DRM_PROTECTED_MESSAGE);

        let auth_only = MediaError::ToolFailed {
            tool: "yt-dlp",
            status: ExitStatus::from_raw(1),
            stderr: "ERROR: HTTP Error 403: Forbidden; sign in required".into(),
        };
        assert_eq!(media_error_message(auth_only), REFRESH_MEDIA_LINK);
    }
}
