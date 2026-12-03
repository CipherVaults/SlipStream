use crate::{
    paths::{canonical_directory, confined_target, ensure_safe_tree, invalid},
    tools::{default_managed_bin_dir, discover_media_toolchain_cached, ToolchainCache},
};
use chrono::Utc;
use slipstream_media::{
    autoupdate::HelperStore, gallery::download_gallery, stream_downloader::MediaTransferControl,
    DownloadOptions, DownloadOutcome, DownloadProgress, MediaPipeline, MediaProgressEvent,
    MediaToolchain,
};
use slipstream_protocol::{
    safe_join_under, sanitize_filename, sanitize_title_to_filename, validate_http_url,
    AddMediaDownloadRequest, AppSettings, TransferKind, TransferSnapshot, TransferStatus,
    UI_SEGMENT_COUNT,
};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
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
    pub speed_limit_bps: Option<u64>,
    pub scans: mpsc::Sender<ScanRequest>,
    pub media_finished: mpsc::UnboundedSender<MediaJobEvent>,
}

pub(crate) struct MediaJob {
    request: AddMediaDownloadRequest,
    directory: PathBuf,
    // The coordinator owns the snapshot position and total for each child job.
    coordinated_entry: bool,
    data: Mutex<MediaData>,
    run: AsyncMutex<Option<MediaRun>>,
    stream_resume: Mutex<Option<StagingDir>>,
    speed_limit: watch::Sender<Option<u64>>,
}

struct MediaData {
    snapshot: TransferSnapshot,
    outputs: Vec<String>,
    playlist: PlaylistProgress,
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
        let mut url = validate_http_url(&request.url).map_err(|error| error.to_string())?;
        let filename = request
            .filename
            .as_deref()
            .map(sanitize_filename)
            .transpose()
            .map_err(|error| error.to_string())?;
        request.filename.clone_from(&filename);
        let _ = url.set_username("");
        let _ = url.set_password(None);
        let mut format_tags = Vec::new();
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
        let now = Utc::now();
        let coordinated_entry = playlist.as_ref().is_some_and(|meta| meta.index.is_some());
        let snapshot = TransferSnapshot {
            id: Uuid::new_v4().to_string(),
            kind: TransferKind::Media,
            status: TransferStatus::Queued,
            filename: filename.unwrap_or_else(|| "Media download".into()),
            source_url: url.to_string(),
            source_domain: url.host_str().unwrap_or_default().to_owned(),
            save_dir: directory.to_string_lossy().into_owned(),
            total_bytes: None,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_speed_bps: 0,
            upload_speed_bps: 0,
            eta_seconds: None,
            active_connections: 0,
            active_peers: 0,
            protocol_label: "yt-dlp".into(),
            format_tags,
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
            request,
            directory,
            coordinated_entry,
            data: Mutex::new(MediaData {
                snapshot,
                outputs: Vec::new(),
                playlist: PlaylistProgress::default(),
            }),
            run: AsyncMutex::new(None),
            stream_resume: Mutex::new(None),
            speed_limit: watch::channel(None).0,
        })
    }

    pub(crate) fn snapshot(&self) -> TransferSnapshot {
        self.data.lock().unwrap().snapshot.clone()
    }

    pub(crate) fn outputs(&self) -> Vec<String> {
        self.data.lock().unwrap().outputs.clone()
    }

    pub(crate) fn request(&self) -> &AddMediaDownloadRequest {
        &self.request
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
        snapshot.status = TransferStatus::Queued;
        snapshot.error_message = None;
        snapshot.updated_at = Utc::now();
        Ok(())
    }

    pub(crate) fn fail_queued_start(&self, error: String) {
        let mut data = self.data.lock().unwrap();
        data.snapshot.status = TransferStatus::Failed;
        data.snapshot.error_message = Some(error);
        data.snapshot.updated_at = Utc::now();
    }

    pub(crate) async fn start(self: &Arc<Self>, options: MediaJobRunOptions) -> Result<(), String> {
        let mut run = self.run.lock().await;
        {
            let mut data = self.data.lock().unwrap();
            let MediaData {
                snapshot, playlist, ..
            } = &mut *data;
            Self::ensure_can_start(snapshot.status)?;
            snapshot.status = TransferStatus::Probing;
            if !snapshot.resumable {
                snapshot.downloaded_bytes = 0;
                snapshot.total_bytes = None;
                snapshot.ui_segments.fill(0.0);
            }
            snapshot.error_message = None;
            snapshot.completion_notice = None;
            snapshot.updated_at = Utc::now();
            if self.request.download_playlist && !self.coordinated_entry {
                snapshot.playlist_index = None;
            }
            *playlist = PlaylistProgress::default();
        }
        if let Some(previous) = run.as_mut() {
            let _ = (&mut previous.task).await;
        }
        self.set_speed_limit(options.speed_limit_bps);
        let (stop, stopped) = watch::channel(false);
        let job = self.clone();
        let task = tokio::spawn(async move { job.download(options, stopped).await });
        *run = Some(MediaRun { stop, task });
        Ok(())
    }

    pub(crate) fn set_speed_limit(&self, rate: Option<u64>) {
        self.speed_limit.send_replace(rate);
        self.data.lock().unwrap().snapshot.speed_limit_bps = rate;
    }

    pub(crate) async fn stop(&self, status: TransferStatus) -> Result<(), String> {
        self.stop_with(status, status == TransferStatus::Canceled)
            .await
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        self.stop_with(TransferStatus::Paused, true).await
    }

    async fn stop_with(&self, status: TransferStatus, allow_finished: bool) -> Result<(), String> {
        let mut run = self.run.lock().await;
        if let Some(current) = run.as_mut() {
            current.stop.send_replace(true);
            let outcome = (&mut current.task).await;
            *run = None;
            outcome.map_err(|error| error.to_string())?;
        }
        if status == TransferStatus::Canceled {
            self.stream_resume.lock().unwrap().take();
        }
        let mut data = self.data.lock().unwrap();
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
            snapshot.download_speed_bps = 0;
            snapshot.eta_seconds = None;
            snapshot.active_connections = 0;
            snapshot.updated_at = Utc::now();
        }
        Ok(())
    }

    async fn download(&self, options: MediaJobRunOptions, mut stopped: watch::Receiver<bool>) {
        let MediaJobRunOptions {
            settings,
            resource_dir,
            toolchain_cache,
            download,
            speed_limit_bps: _,
            scans,
            media_finished,
        } = options;
        let (tx, mut rx) = mpsc::channel(16);
        let result = {
            let operation =
                self.stage_download(&toolchain_cache, settings, resource_dir, download, tx);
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
                let directory = self.directory.clone();
                let result = tokio::task::spawn_blocking(move || {
                    publish(&directory, stage, &paths, |source, target| {
                        fs::hard_link(source, target)
                    })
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
        let snapshot = &mut data.snapshot;
        snapshot.download_speed_bps = 0;
        snapshot.eta_seconds = None;
        snapshot.active_connections = 0;
        snapshot.updated_at = Utc::now();
        match outcome {
            Ok(bytes) => {
                self.stream_resume.lock().unwrap().take();
                snapshot.status = TransferStatus::Completed;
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
                snapshot.error_message = Some(error.to_string());
            }
        }
        let _ = media_finished.send(MediaJobEvent::Finished {
            transfer_id: snapshot.id.clone(),
            playlist_id: snapshot.playlist_id.clone(),
        });
    }

    async fn stage_download(
        &self,
        toolchain_cache: &ToolchainCache,
        settings: AppSettings,
        resource_dir: Option<PathBuf>,
        mut options: DownloadOptions,
        progress: mpsc::Sender<MediaProgressEvent>,
    ) -> Result<(StagingDir, DownloadOutcome), String> {
        let store = media_helper_store()?;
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
        let stage = StagingDir(path);
        if self.request.gallery {
            options.gallery_flat = true;
            let paths = download_gallery(
                &self.request.url,
                &stage.0,
                &options,
                &settings,
                store.as_ref(),
                Some(&progress),
            )
            .await
            .map_err(|error| error.to_string())?;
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
        if !self.request.download_playlist && self.request.playlist_items.is_none() {
            options.stream_resume_dir = Some(self.stream_resume_dir()?);
        }
        options.stream_control = Some(MediaTransferControl {
            speed_limit: self.speed_limit.subscribe(),
        });
        let mut request = self.request.clone();
        request.save_dir = Some(stage.0.to_string_lossy().into_owned());
        let pipeline = MediaPipeline::new(tools, &stage.0).create_save_dir(false);
        let outcome = pipeline
            .download_with_summary(&request, &options, Some(&progress))
            .await
            .map_err(|error| error.to_string())?;
        Ok((stage, outcome))
    }

    fn stream_resume_dir(&self) -> Result<PathBuf, String> {
        let mut checkpoint = self.stream_resume.lock().unwrap();
        if let Some(path) = checkpoint.as_ref().map(|stage| &stage.0) {
            let resolved = canonical_directory(path).map_err(|error| error.to_string())?;
            if &resolved != path {
                return Err("media checkpoint directory changed".into());
            }
            return Ok(resolved);
        }
        let path = self
            .directory
            .join(format!(".slipstream-ranges-{}", Uuid::new_v4()));
        fs::create_dir(&path).map_err(|error| error.to_string())?;
        *checkpoint = Some(StagingDir(path.clone()));
        Ok(path)
    }

    fn progress(&self, event: MediaProgressEvent) {
        let mut data = self.data.lock().unwrap();
        let MediaData {
            snapshot, playlist, ..
        } = &mut *data;
        match event {
            MediaProgressEvent::Probing => snapshot.status = TransferStatus::Probing,
            MediaProgressEvent::Probed {
                title,
                is_playlist,
                playlist_count,
            } => {
                if (is_playlist && !self.coordinated_entry) || self.request.filename.is_none() {
                    if let Ok(name) = sanitize_title_to_filename(&title, "txt") {
                        snapshot.filename = name.strip_suffix(".txt").unwrap_or(&name).to_owned();
                    }
                }
                playlist.count = if is_playlist {
                    playlist_count.filter(|&count| count > 0)
                } else {
                    Some(1)
                };
                if is_playlist && !self.coordinated_entry {
                    snapshot.playlist_total = playlist.count;
                }
            }
            MediaProgressEvent::Downloading(progress) => {
                update_download(snapshot, &progress, progress.percent().map(|p| p * 0.5));
            }
            MediaProgressEvent::DirectDownloading(progress) => {
                snapshot.resumable = !self.request.gallery;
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
                if !self.coordinated_entry
                    && (self.request.download_playlist
                        || self.request.playlist_items.is_some()
                        || snapshot.playlist_total.is_some())
                {
                    snapshot.playlist_index = playlist.index;
                    snapshot.playlist_total = playlist.count;
                }
                update_download(snapshot, &progress, percent);
            }
            MediaProgressEvent::Remuxing(_) => {
                snapshot.status = TransferStatus::Remuxing;
                snapshot.download_speed_bps = 0;
                snapshot.eta_seconds = None;
                snapshot.active_connections = 0;
            }
            MediaProgressEvent::Completed { .. } | MediaProgressEvent::Failed { .. } => return,
        }
        snapshot.updated_at = Utc::now();
    }
}

fn update_download(
    snapshot: &mut TransferSnapshot,
    progress: &DownloadProgress,
    percent: Option<f32>,
) {
    snapshot.status = TransferStatus::Active;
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
        job.progress(MediaProgressEvent::Probed {
            title: "Single Video".into(),
            is_playlist: false,
            playlist_count: None,
        });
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
}
