use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsString,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use slipstream_protocol::{
    safe_join_under, sanitize_filename, sanitize_title_to_filename, validate_http_url,
    validate_safe_filename_component, AddMediaDownloadRequest, AudioPreset, MediaContainer,
    MediaPhase, MediaProbeResult, TransferStatus,
};
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt},
    sync::{mpsc::Sender, Notify},
};
use uuid::Uuid;

mod direct;

use crate::{
    args::{
        container_extension, ensure_default_user_agent_for_url, extension, is_http_403_error,
        is_youtube_cookie_reload_error, local_demuxer, sidecar_path, validate_filename,
        validate_local_path, validate_subtitle_language, DOWNLOAD_PROGRESS_PREFIX,
    },
    motw::{is_regular_file, is_reparse_point, write_mark_of_the_web},
    subtitles::{
        deduplicate_subtitle_file, download_thumbnail_url, resolve_best_thumbnail_from_probe,
        select_subtitle_language, SubtitlesOnlyOptions, SubtitlesOnlyOutcome,
        ThumbnailDownloadOptions, ThumbnailOutcome,
    },
    toolchain::{command, spawn_sidecar, ExtractionRuntime, ResolvedBinary},
    BuildFfmpegArgs, BuildYtDlpArgs, MediaError, MediaToolchain, ProbeOptions,
};

#[derive(Debug, Clone, PartialEq)]
pub enum MediaProgressEvent {
    Probing,
    Phase(MediaPhase),
    Probed {
        title: String,
        is_playlist: bool,
        playlist_count: Option<u32>,
    },
    Downloading(DownloadProgress),
    DirectDownloading(DownloadProgress),
    PlaylistDownloading {
        progress: DownloadProgress,
        /// Download ordinal across the whole yt-dlp invocation.
        playlist_index: u32,
        playlist_count: Option<u32>,
        format_id: Option<String>,
    },
    Remuxing(FfmpegProgress),
    Completed {
        paths: Vec<PathBuf>,
    },
    Failed {
        message: String,
    },
}

impl MediaProgressEvent {
    pub fn transfer_status(&self) -> TransferStatus {
        match self {
            Self::Probing
            | Self::Probed { .. }
            | Self::Phase(MediaPhase::Probing | MediaPhase::Connecting) => TransferStatus::Probing,
            Self::Phase(MediaPhase::Merging | MediaPhase::Verifying) => TransferStatus::Remuxing,
            Self::Phase(MediaPhase::Completed) => TransferStatus::Completed,
            Self::Phase(_) => TransferStatus::Active,
            Self::Downloading(_)
            | Self::DirectDownloading(_)
            | Self::PlaylistDownloading { .. } => TransferStatus::Active,
            Self::Remuxing(_) => TransferStatus::Remuxing,
            Self::Completed { .. } => TransferStatus::Completed,
            Self::Failed { .. } => TransferStatus::Failed,
        }
    }
}

impl From<&MediaProgressEvent> for TransferStatus {
    fn from(event: &MediaProgressEvent) -> Self {
        event.transfer_status()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DownloadProgress {
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: Option<u64>,
    pub eta_seconds: Option<u64>,
}

impl DownloadProgress {
    pub fn percent(&self) -> Option<f32> {
        let total = self.total_bytes.filter(|&bytes| bytes > 0)?;
        let pct = (self.downloaded_bytes as f64 / total as f64) * 100.0;
        Some(pct.clamp(0.0, 99.0) as f32)
    }
}

pub fn parse_ytdlp_progress_line(line: &str) -> Option<DownloadProgress> {
    match parse_ytdlp_progress_event(line)? {
        MediaProgressEvent::Downloading(progress)
        | MediaProgressEvent::PlaylistDownloading { progress, .. } => Some(progress),
        _ => None,
    }
}

fn parse_ytdlp_progress_event(line: &str) -> Option<MediaProgressEvent> {
    let parts: Vec<_> = line
        .trim()
        .strip_prefix(DOWNLOAD_PROGRESS_PREFIX)?
        .split('|')
        .collect();
    let [downloaded, total, estimated_total, speed, eta, playlist @ ..] = parts.as_slice() else {
        return None;
    };
    let progress = DownloadProgress {
        downloaded_bytes: downloaded.parse().ok()?,
        total_bytes: total.parse().ok().or_else(|| estimated_total.parse().ok()),
        speed_bps: nonnegative_number(speed),
        eta_seconds: nonnegative_number(eta),
    };
    match playlist {
        [] => Some(MediaProgressEvent::Downloading(progress)),
        [index, count] | [index, count, _] => {
            let Some(playlist_index) = index.parse::<u32>().ok().filter(|&index| index > 0) else {
                return Some(MediaProgressEvent::Downloading(progress));
            };
            Some(MediaProgressEvent::PlaylistDownloading {
                progress,
                playlist_index,
                playlist_count: count.parse::<u32>().ok().filter(|&count| count > 0),
                format_id: playlist
                    .get(2)
                    .filter(|&&id| id != "NA")
                    .map(|&id| id.to_owned()),
            })
        }
        _ => None,
    }
}

fn nonnegative_number(value: &str) -> Option<u64> {
    value.parse().ok().or_else(|| {
        let value: f64 = value.parse().ok()?;
        (value >= 0.0 && value < u64::MAX as f64).then_some(value as u64)
    })
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct FfmpegProgress {
    pub out_time_micros: Option<u64>,
    pub total_bytes: Option<u64>,
    pub speed: Option<f32>,
    pub finished: bool,
    /// Overall job percentage for direct downloads, including muxing.
    pub combined_percent: Option<f32>,
}

impl FfmpegProgress {
    pub fn percent(&self, total_duration_micros: u64) -> Option<f32> {
        if self.finished {
            return Some(99.0);
        }
        if total_duration_micros == 0 {
            return None;
        }
        let elapsed = self.out_time_micros?;
        let pct = (elapsed as f64 / total_duration_micros as f64) * 100.0;
        Some(pct.clamp(0.0, 99.0) as f32)
    }
}

#[derive(Debug, Default)]
pub struct FfmpegProgressParser(FfmpegProgress);

impl FfmpegProgressParser {
    pub fn push_line(&mut self, line: &str) -> Option<FfmpegProgress> {
        let (key, value) = line.trim().split_once('=')?;
        match key {
            "out_time_us" => self.0.out_time_micros = nonnegative_number(value),
            "total_size" => self.0.total_bytes = value.parse().ok(),
            "speed" => {
                self.0.speed = value
                    .trim()
                    .strip_suffix('x')
                    .and_then(|speed| speed.parse::<f32>().ok())
                    .filter(|speed| speed.is_finite() && *speed >= 0.0)
            }
            "progress" if matches!(value, "continue" | "end") => {
                self.0.finished = value == "end";
                return Some(std::mem::take(&mut self.0));
            }
            _ => {}
        }
        None
    }
}

#[derive(Debug, Default, Clone)]
pub struct MediaMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub comment: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SubtitleInput {
    pub path: PathBuf,
    pub language: String,
}

#[derive(Debug, Default, Clone)]
pub struct LocalMediaOptions {
    pub normalize_audio: bool,
    pub subtitles: Vec<SubtitleInput>,
    pub cover_art: Option<PathBuf>,
    pub metadata: MediaMetadata,
    /// When converting a downloaded file, supply its source to preserve the Internet zone marker.
    pub source_url: Option<String>,
}

#[derive(Debug, Default, Clone)]
pub struct DownloadOptions {
    pub playlist: bool,
    pub embed_cover_art: bool,
    pub metadata: MediaMetadata,
    pub pre_probe: Option<MediaProbeResult>,
    pub cache_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub cookies_from_browser: Option<String>,
    pub cookies_file: Option<PathBuf>,
    pub sponsorblock_remove: Vec<String>,
    pub embed_chapters: bool,
    pub split_chapters: bool,
    pub embed_thumbnail: bool,
    pub embed_metadata: bool,
    pub clip_range: Option<(u64, u64)>,
    pub filename_template: String,
    /// A private, job-owned directory retained across pause and resume.
    pub stream_resume_dir: Option<PathBuf>,
    pub stream_control: Option<crate::stream_downloader::MediaTransferControl>,
    /// Prioritize downloading chunk 0 (header bytes) first for eligible
    /// single-file progressive direct media downloads to enable preview-while-downloading.
    pub sequential_head_priority: bool,
    /// Publish gallery images directly in the job staging directory.
    pub gallery_flat: bool,
    /// Honor the desktop preference and Windows attachment policy.
    pub skip_download_mark: bool,
}

/// Expand literal metadata placeholders into a safe filename stem.
pub fn format_media_filename(
    template: &str,
    title: &str,
    uploader: Option<&str>,
    date: Option<&str>,
    id: Option<&str>,
    index: Option<u32>,
) -> String {
    let index = index.map(|index| index.to_string());
    let template = if template.is_empty() {
        "{title}"
    } else {
        template
    };
    let mut rendered = String::new();
    let mut rest = template;
    while let Some((prefix, after_open)) = rest.split_once('{') {
        rendered.push_str(prefix);
        let Some((field, tail)) = after_open.split_once('}') else {
            rest = &rest[prefix.len()..];
            break;
        };
        match field {
            "title" => rendered.push_str(title),
            "uploader" => rendered.push_str(uploader.unwrap_or_default()),
            "date" => rendered.push_str(date.unwrap_or_default()),
            "id" => rendered.push_str(id.unwrap_or_default()),
            "index" => rendered.push_str(index.as_deref().unwrap_or_default()),
            _ => rendered.push_str(&rest[prefix.len()..prefix.len() + field.len() + 2]),
        }
        rest = tail;
    }
    rendered.push_str(rest);
    sanitize_title_to_filename(&rendered, "tmp")
        .ok()
        .and_then(|filename| filename.strip_suffix(".tmp").map(str::to_owned))
        .unwrap_or_else(|| "download".into())
}

#[derive(Debug)]
pub struct DownloadOutcome {
    pub paths: Vec<PathBuf>,
    pub completion_notice: Option<String>,
}

#[derive(Debug, Clone)]
pub struct MediaPipeline {
    tools: MediaToolchain,
    default_save_dir: PathBuf,
    create_save_dir: bool,
}

impl MediaPipeline {
    pub fn new(tools: MediaToolchain, default_save_dir: impl Into<PathBuf>) -> Self {
        Self {
            tools,
            default_save_dir: default_save_dir.into(),
            create_save_dir: true,
        }
    }

    pub fn create_save_dir(mut self, create: bool) -> Self {
        self.create_save_dir = create;
        self
    }

    /// A receiver can consume events concurrently with the operation. Phase and
    /// terminal events honor channel backpressure. Intermediate samples may be coalesced.
    pub async fn download(
        &self,
        request: &AddMediaDownloadRequest,
        options: &DownloadOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<Vec<PathBuf>, MediaError> {
        self.download_with_summary(request, options, progress)
            .await
            .map(|outcome| outcome.paths)
    }

    pub fn download_with_summary<'a>(
        &'a self,
        request: &'a AddMediaDownloadRequest,
        options: &'a DownloadOptions,
        progress: Option<&'a Sender<MediaProgressEvent>>,
    ) -> Pin<Box<dyn Future<Output = Result<DownloadOutcome, MediaError>> + Send + 'a>> {
        Box::pin(async move {
            let result = if request.gallery {
                self.download_gallery(request, options, progress).await
            } else {
                self.download_with_update(request, options, progress).await
            };
            let result = result.map_err(|error| {
                crate::args::protect_ytdlp_error(
                    error,
                    options.proxy.as_deref(),
                    options.cookies_from_browser.as_deref(),
                    options.cookies_file.as_deref(),
                )
            });
            emit_result(
                progress,
                result.as_ref().map(|outcome| outcome.paths.as_slice()),
            )
            .await;
            result
        })
    }

    async fn download_gallery(
        &self,
        request: &AddMediaDownloadRequest,
        options: &DownloadOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<DownloadOutcome, MediaError> {
        let save_dir = request
            .save_dir
            .as_deref()
            .map(Path::new)
            .unwrap_or(&self.default_save_dir);
        let save_dir = canonical_save_dir(save_dir, self.create_save_dir).await?;
        let (custom, store, auto_update) = self.tools.gallery_config();
        let paths = crate::gallery::download(
            &request.url,
            &save_dir,
            options,
            custom,
            store,
            auto_update,
            progress,
        )
        .await?;
        Ok(DownloadOutcome {
            paths,
            completion_notice: None,
        })
    }

    async fn download_with_update(
        &self,
        request: &AddMediaDownloadRequest,
        options: &DownloadOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<DownloadOutcome, MediaError> {
        let (tools, leases) = self.tools.for_job().await?;
        let previous = tools.require_ytdlp()?.clone();
        crate::autoupdate::retry_stale(
            (tools, leases, None),
            |(tools, leases, updated)| async move {
                let _leases = (leases, updated);
                let mut pipeline = self.clone();
                pipeline.tools = tools;
                Box::pin(pipeline.download_inner(request, options, progress)).await
            },
            async {
                if let Some(updated) = self.tools.update_ytdlp(&previous).await? {
                    let (tools, _leases) = self.tools.for_job().await?;
                    Ok(Some((
                        tools.with_ytdlp(updated.resolved()),
                        _leases,
                        Some(updated),
                    )))
                } else {
                    Ok(None)
                }
            },
        )
        .await
    }

    pub async fn remux(
        &self,
        input: &Path,
        filename: &str,
        container: MediaContainer,
        options: &LocalMediaOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<PathBuf, MediaError> {
        Box::pin(self.process_local(
            LocalJob {
                input,
                filename,
                conversion: Conversion::Remux(container),
                options,
            },
            progress,
        ))
        .await
    }

    pub async fn extract_audio(
        &self,
        input: &Path,
        filename: &str,
        preset: AudioPreset,
        options: &LocalMediaOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<PathBuf, MediaError> {
        Box::pin(self.process_local(
            LocalJob {
                input,
                filename,
                conversion: if preset == AudioPreset::Original {
                    Conversion::OriginalAudio(original_audio_container(input))
                } else {
                    Conversion::Audio(preset)
                },
                options,
            },
            progress,
        ))
        .await
    }

    /// 1-click subtitles-only download for a single video or batch playlist.
    ///
    /// Selects language in priority order (`preferred_lang` with `"original"` alias ->
    /// `original_lang` -> first available track), runs `yt-dlp --skip-download`,
    /// optionally de-duplicates YouTube rolling SRT/VTT overlaps, and publishes
    /// the clean subtitle files into `save_dir`.
    pub async fn download_subtitles_only(
        &self,
        url: &str,
        save_dir: Option<&Path>,
        options: &SubtitlesOnlyOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<SubtitlesOnlyOutcome, MediaError> {
        validate_http_url(url)?;
        let (tools, _leases) = self.tools.for_job().await?;
        let binary = tools.require_ytdlp()?;
        let save_dir = canonical_save_dir(
            save_dir.unwrap_or(&self.default_save_dir),
            self.create_save_dir,
        )
        .await?;
        let stage = Stage::create(&save_dir).await?;
        let mut runtime = tools.extraction_runtime(url).await?;
        let probe_options = ProbeOptions {
            playlist: options.playlist,
            playlist_page_start: None,
            cache_dir: options.cache_dir.clone(),
            headers: options.headers.clone(),
            proxy: options.proxy.clone(),
            cookies_from_browser: options.cookies_from_browser.clone(),
            cookies_file: options.cookies_file.clone(),
        };

        emit(progress, MediaProgressEvent::Probing).await;
        let probe =
            crate::probe::probe_with_runtime(binary, url, &probe_options, &mut runtime).await?;

        let selected_lang = if options.playlist {
            options
                .preferred_lang
                .as_deref()
                .map(str::trim)
                .filter(|lang| !lang.is_empty() && !lang.eq_ignore_ascii_case("original"))
                .map(str::to_owned)
                .or_else(|| options.original_lang.clone())
                .unwrap_or_else(|| "en".to_owned())
        } else {
            select_subtitle_language(
                &probe.subtitles,
                options.preferred_lang.as_deref(),
                options.original_lang.as_deref(),
            )
            .ok_or(MediaError::NoMedia)?
        };
        validate_subtitle_language(&selected_lang)?;

        let mut builder = crate::probe::apply_probe_options(
            BuildYtDlpArgs::download(options.playlist),
            url,
            &probe_options,
            runtime.selected(),
        )?
        .skip_download()
        .subtitles(std::slice::from_ref(&selected_lang))?;
        if let Some(items) = options.playlist_items.as_deref() {
            builder = builder.playlist_items(items)?;
        }

        emit(progress, MediaProgressEvent::Phase(MediaPhase::Connecting)).await;
        run_ytdlp_download(binary, &builder, url, &stage, progress, &mut runtime).await?;

        let mut staged_subs = Vec::new();
        let mut entries = fs::read_dir(&stage.path)
            .await
            .map_err(|err| MediaError::io("read downloaded subtitles", &stage.path, err))?;
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| MediaError::io("read staged subtitle", &stage.path, err))?
        {
            let path = entry.path();
            let ext = extension(&path);
            if matches!(ext.as_str(), "srt" | "vtt") {
                if options.deduplicate {
                    deduplicate_subtitle_file(&path).await?;
                }
                let meta = fs::metadata(&path)
                    .await
                    .map_err(|err| MediaError::io("inspect staged subtitle", &path, err))?;
                if meta.len() > 0 {
                    staged_subs.push(path);
                }
            }
        }
        staged_subs.sort();
        if staged_subs.is_empty() {
            return Err(MediaError::NoMedia);
        }

        let mut ready = Vec::with_capacity(staged_subs.len());
        let multiple = staged_subs.len() > 1;
        for (idx, staged) in staged_subs.into_iter().enumerate() {
            let ext = extension(&staged);
            let stem = if multiple {
                format!("{}-{:03}.{selected_lang}", probe.title, idx + 1)
            } else {
                format!("{}.{selected_lang}", probe.title)
            };
            let name = sanitize_title_to_filename(&stem, &ext)?;
            let dest = destination(&save_dir, &name).await?;
            ready.push((staged, dest));
        }

        let paths = stage
            .publish(&ready, (!options.skip_download_mark).then_some(url))
            .await?;
        Ok(SubtitlesOnlyOutcome {
            language: selected_lang,
            paths,
        })
    }

    /// 1-click thumbnail-only download for a video URL or pre-probed metadata.
    pub async fn download_thumbnail_only(
        &self,
        url: &str,
        save_dir: Option<&Path>,
        options: &ThumbnailDownloadOptions,
    ) -> Result<ThumbnailOutcome, MediaError> {
        validate_http_url(url)?;
        let probe = match options.pre_probe.clone() {
            Some(probe) => probe,
            None => {
                let probe_options = ProbeOptions {
                    playlist: false,
                    playlist_page_start: None,
                    cache_dir: options.cache_dir.clone(),
                    headers: options.headers.clone(),
                    proxy: options.proxy.clone(),
                    cookies_from_browser: options.cookies_from_browser.clone(),
                    cookies_file: options.cookies_file.clone(),
                };
                crate::probe_url(&self.tools, url, probe_options).await?
            }
        };
        let thumb_url = resolve_best_thumbnail_from_probe(&probe).ok_or(MediaError::NoMedia)?;
        let title_stem = options
            .filename_stem
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&probe.title);
        let target_dir = save_dir.unwrap_or(&self.default_save_dir);
        download_thumbnail_url(&thumb_url, target_dir, title_stem, &options.headers).await
    }

    async fn process_local(
        &self,
        job: LocalJob<'_>,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<PathBuf, MediaError> {
        let result = async {
            if let Some(url) = &job.options.source_url {
                validate_http_url(url)?;
            }
            let save_dir = canonical_save_dir(&self.default_save_dir, self.create_save_dir).await?;
            let destination = destination(&save_dir, job.filename).await?;
            let stage = Stage::create(&save_dir).await?;
            let output = stage.path.join(format!(
                "output.{}",
                container_extension(job.conversion.container())
            ));
            let (tools, _leases) = self.tools.for_job().await?;
            let mut active = self.clone();
            active.tools = tools;
            active
                .convert(job.input, &output, job.conversion, job.options, progress)
                .await?;
            stage
                .publish(&[(output, destination)], job.options.source_url.as_deref())
                .await
        }
        .await;
        emit_result(progress, result.as_ref().map(Vec::as_slice)).await;
        result.map(|mut files| files.remove(0))
    }

    async fn download_inner(
        &self,
        request: &AddMediaDownloadRequest,
        options: &DownloadOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<DownloadOutcome, MediaError> {
        let url = validate_http_url(&request.url)?;
        let playlist =
            options.playlist || request.download_playlist || request.playlist_items.is_some();
        let named_single_item = request.filename.is_some()
            && request
                .playlist_items
                .as_deref()
                .is_some_and(|items| items.parse::<u32>().is_ok());
        let binary = self.tools.require_ytdlp()?;
        let preset = download_audio_preset(request)?;
        let youtube = crate::args::is_youtube_url(&request.url);
        let filename = prevalidate_download_filename(
            request.filename.as_deref(),
            preset,
            request.target_container,
            playlist && !named_single_item,
        )?;
        if request.max_height.is_some() && (preset.is_some() || request.format_id.is_some()) {
            return Err(MediaError::argument(
                "maximum video height",
                "cannot be combined with an audio preset or explicit format ID",
            ));
        }
        let mut builder = BuildYtDlpArgs::download(playlist)
            .retries(10)
            .fragment_retries(10)
            .concurrent_fragments(4)
            .ffmpeg_location(&self.tools.ffmpeg().path)?
            .merge_output_format(request.target_container)
            .headers(&ensure_default_user_agent_for_url(
                &request.url,
                &request.headers,
            ))?;
        if !playlist {
            builder = builder.track_stream_progress();
        }
        if let Some(dir) = &options.cache_dir {
            builder = builder.cache_dir(dir)?;
        }
        if let Some(proxy) = &options.proxy {
            builder = builder.proxy(proxy)?;
        }
        if let Some(browser) = &options.cookies_from_browser {
            builder = builder.cookies_from_browser(browser)?;
        }
        if let Some(cookies_file) = &options.cookies_file {
            builder = builder.cookies_file(cookies_file)?;
        }
        let categories = if request.sponsorblock_categories.is_empty() {
            &options.sponsorblock_remove
        } else {
            &request.sponsorblock_categories
        };
        builder = builder.sponsorblock_remove(categories)?;
        if options.embed_chapters || request.embed_chapters {
            builder = builder.embed_chapters();
        }
        if options.split_chapters || request.split_chapters {
            builder = builder.split_chapters(playlist);
        }
        if (options.embed_thumbnail || request.embed_thumbnail) && preset.is_none() {
            builder = builder.embed_thumbnail();
        }
        if options.embed_metadata {
            builder = builder.add_metadata();
        }
        let legacy_clip = match (request.clip_start_seconds, request.clip_end_seconds) {
            (Some(start), Some(end)) => Some((start, end)),
            (None, None) => options.clip_range,
            _ => {
                return Err(MediaError::argument(
                    "clip range",
                    "start and end are required",
                ))
            }
        };
        let (clip, fractional) = match (request.clip_start_sec, request.clip_end_sec) {
            (Some(start), Some(end)) => (Some((start, end)), true),
            (None, None) => (
                legacy_clip.map(|(start, end)| (start as f64, end as f64)),
                false,
            ),
            _ => {
                return Err(MediaError::argument(
                    "clip range",
                    "start and end are required",
                ))
            }
        };
        if fractional {
            let (start, end) = clip.expect("fractional clip bounds");
            builder = builder.fractional_sections(start, end)?;
        } else if let Some((start, end)) = legacy_clip {
            builder = builder.download_sections(start, end)?;
        }
        if let Some(items) = &request.playlist_items {
            builder = builder.playlist_items(items)?;
        }
        builder = builder.subtitles(&request.embed_subtitles_langs)?;
        let cover_art = options.embed_cover_art
            || (options.embed_thumbnail || request.embed_thumbnail) && preset.is_some();
        if cover_art {
            builder = builder.write_thumbnail().convert_thumbnail_to_png();
        }
        let fallback_builder = (!playlist && !request.strict_format && request.format_id.is_some())
            .then(|| builder.clone());
        builder = select_format(builder, request, playlist, preset)?;

        let save_dir = request
            .save_dir
            .as_deref()
            .map(Path::new)
            .unwrap_or(&self.default_save_dir);
        let save_dir = canonical_save_dir(save_dir, self.create_save_dir).await?;
        let stage = Stage::create(&save_dir).await?;
        emit(progress, MediaProgressEvent::Probing).await;
        let mut runtime = self.tools.extraction_runtime(&request.url).await?;
        let probe_options = ProbeOptions {
            playlist,
            playlist_page_start: None,
            cache_dir: options.cache_dir.clone(),
            headers: request.headers.clone(),
            proxy: options.proxy.clone(),
            cookies_from_browser: options.cookies_from_browser.clone(),
            cookies_file: options.cookies_file.clone(),
        };
        let probe = match options.pre_probe.as_ref().filter(|probe| {
            validate_http_url(&probe.source_url).is_ok_and(|source| source == url)
                && validate_probe_matches_mode(playlist, probe, &request.url).is_ok()
        }) {
            Some(probe) => probe.clone(),
            None => {
                crate::probe::probe_with_runtime(binary, &request.url, &probe_options, &mut runtime)
                    .await?
            }
        };
        validate_probe_matches_mode(playlist, &probe, &request.url)?;
        let selected_count =
            playlist_selection_count(probe.playlist_count, request.playlist_items.as_deref());
        emit(
            progress,
            MediaProgressEvent::Probed {
                title: probe.title.clone(),
                is_playlist: probe.is_playlist,
                playlist_count: selected_count.and_then(|count| u32::try_from(count).ok()),
            },
        )
        .await;
        if !playlist
            && probe.has_direct_http_formats
            && categories.is_empty()
            && !options.split_chapters
            && !request.split_chapters
            && options.proxy.is_none()
            && options.cookies_from_browser.is_none()
            && options.cookies_file.is_none()
        {
            let direct = direct::DirectJob {
                request,
                options,
                probe: &probe,
                probe_options: &probe_options,
                binary,
                runtime: runtime.selected(),
                extract_timeout: runtime
                    .startup_timeout()
                    .unwrap_or(Duration::from_secs(30))
                    .min(Duration::from_secs(30)),
                stage: &stage,
                preset,
                clip,
                cover_art,
                filename: filename.as_deref(),
                progress,
            };
            if let Some(outcome) = Box::pin(direct.run(self)).await? {
                return Ok(outcome);
            }
        }
        emit(progress, MediaProgressEvent::Phase(MediaPhase::Connecting)).await;
        let mut used_ipv4 = false;
        let has_cookies = builder.has_cookie_args();
        let mut download = match run_ytdlp_download(
            binary,
            &builder,
            &request.url,
            &stage,
            progress,
            &mut runtime,
        )
        .await
        {
            Err(err) if youtube && has_cookies && is_youtube_cookie_reload_error(&err) => {
                tracing::warn!(
                    "YouTube download returned a cookie/session reload error; retrying once without cookies"
                );
                stage.clear_failed_attempt().await?;
                run_ytdlp_download(
                    binary,
                    &builder.without_cookies(),
                    &request.url,
                    &stage,
                    progress,
                    &mut runtime,
                )
                .await
            }
            Err(err) if !playlist && is_http_403_error(&err) => {
                used_ipv4 = true;
                emit(
                    progress,
                    MediaProgressEvent::Phase(MediaPhase::RetryingIpv4),
                )
                .await;
                // Same selector and output template. The sidecar resumes compatible part files.
                run_ytdlp_download(
                    binary,
                    &builder.force_ipv4(),
                    &request.url,
                    &stage,
                    progress,
                    &mut runtime,
                )
                .await
            }
            result => result,
        };
        let mut fallback_notice = None;
        if let (Err(err), Some(fallback_builder)) = (&download, fallback_builder) {
            if is_format_unavailable_error(err) {
                emit(
                    progress,
                    MediaProgressEvent::Phase(MediaPhase::RetryingFormat),
                )
                .await;
                stage.clear_failed_attempt().await?;
                let fallback_format = if preset.is_some() {
                    "bestaudio/best"
                } else {
                    "bestvideo+bestaudio/best"
                };
                tracing::warn!(
                    requested_format = ?request.format_id,
                    "retrying single-video download with fallback format"
                );
                let fallback_builder = if let Some(language) = &request.audio_language {
                    fallback_builder.audio_language(
                        language,
                        None,
                        preset.is_some(),
                        request.max_height,
                    )?
                } else {
                    fallback_builder.format(fallback_format)?
                };
                let fallback_builder = if used_ipv4 {
                    fallback_builder.force_ipv4()
                } else {
                    fallback_builder
                };
                if let Some(id) = &request.format_id {
                    fallback_notice = Some(format!("Requested format {id} was unavailable. Downloaded fallback quality instead."));
                }
                download = run_ytdlp_download(
                    binary,
                    &fallback_builder,
                    &request.url,
                    &stage,
                    progress,
                    &mut runtime,
                )
                .await;
            }
        }
        let download = download.map_err(|error| {
            crate::probe::runtime_diagnostic(error, youtube && runtime.selected().is_none())
        });
        let download = match download {
            Err(MediaError::ToolFailed { status, .. })
                if playlist && matches!(status.code(), Some(1 | 101)) =>
            {
                download
            }
            result => {
                result?;
                Ok(())
            }
        };
        let media = match stage.downloaded_items().await {
            Err(MediaError::NoMedia) => {
                download?;
                return Err(MediaError::NoMedia);
            }
            items => items?,
        };
        let download_failed = download.is_err();
        if download.is_err() {
            tracing::warn!(
                items = media.len(),
                "continuing with downloaded playlist items"
            );
        }
        let media_count = media
            .keys()
            .filter(|&&(_, _, chapter)| chapter == 0)
            .count();
        let numbered = (playlist && !named_single_item) || media_count > 1;
        // Some extractors omit unavailable entries from the flat probe. Only
        // use its titles when every downloaded index aligns with the full list.
        let titles_aligned = playlist
            && request.playlist_items.is_none()
            && selected_count == Some(media_count as u64)
            && media
                .keys()
                .filter(|&&(_, _, chapter)| chapter == 0)
                .map(|&(_, index, _)| index)
                .eq(1..=media.len() as u64);
        let mut ready = Vec::with_capacity(media.len());
        let mut indices = HashSet::new();
        let mut first_processing_error = None;
        let mut missing_subtitles = 0;
        let mut published_items = 0;
        for ((ordinal, index, chapter), mut item) in media {
            let duplicate = (chapter == 0 && !indices.insert(index)).then_some(ordinal);
            let input = item.media.take().ok_or(MediaError::NoMedia)?;
            let mut local_options = LocalMediaOptions {
                normalize_audio: request.normalize_audio,
                metadata: options.metadata.clone(),
                ..LocalMediaOptions::default()
            };
            let mut missing_requested_subtitle = false;
            for lang in request
                .embed_subtitles_langs
                .iter()
                .filter(|_| chapter == 0)
            {
                if let Some(path) = item.subtitles.get(lang) {
                    local_options.subtitles.push(SubtitleInput {
                        path: path.clone(),
                        language: lang.clone(),
                    });
                } else if !playlist {
                    return Err(MediaError::argument("missing downloaded subtitle", lang));
                } else {
                    missing_requested_subtitle = true;
                }
            }
            if cover_art && chapter == 0 {
                local_options.cover_art = item.cover;
                if !playlist && local_options.cover_art.is_none() {
                    return Err(MediaError::InvalidToolOutput {
                        tool: "yt-dlp",
                        kind: "downloaded cover art",
                    });
                }
            }
            let native_container = default_container(&input);
            let target_matches_native = request.target_container.is_none()
                || request.target_container == Some(native_container);
            let already_clean_container = request.lossless_remux
                && target_matches_native
                && preset.is_none()
                && !local_options.requires_conversion()
                && match extension(&input).as_str() {
                    "mp4" | "m4a" => self.detects_demuxer(&input, "mov,mpegts", "mov").await,
                    "mkv" | "webm" => {
                        self.detects_demuxer(&input, "matroska,mpegts", "matroska")
                            .await
                    }
                    _ => false,
                };
            let mut conversion = preset
                .map(|preset| {
                    if preset == AudioPreset::Original {
                        Conversion::OriginalAudio(original_audio_container(&input))
                    } else {
                        Conversion::Audio(preset)
                    }
                })
                .or_else(|| {
                    if already_clean_container {
                        return None;
                    }
                    let needs_conversion =
                        request.lossless_remux || local_options.requires_conversion();
                    request
                        .target_container
                        .or_else(|| needs_conversion.then_some(native_container))
                        .map(Conversion::Remux)
                });
            if playlist && conversion.is_none() {
                match self.playlist_raw_conversion(&input).await {
                    Ok(required) => conversion = required,
                    Err(error) => {
                        tracing::warn!(%error, index, "skipping unreadable playlist item");
                        first_processing_error.get_or_insert(error);
                        continue;
                    }
                }
            }
            let staged = if let Some(conversion) = conversion {
                let mut output = stage.path.join(format!(
                    "output-{ordinal}-{index}-{chapter}.{}",
                    container_extension(conversion.container())
                ));
                let mut result = self
                    .convert(&input, &output, conversion, &local_options, progress)
                    .await;
                if matches!(result, Err(MediaError::ToolFailed { .. }))
                    && request.target_container.is_none()
                    && local_options.cover_art.is_none()
                    && matches!(
                        conversion,
                        Conversion::Remux(MediaContainer::Mp4 | MediaContainer::Webm)
                    )
                {
                    tracing::warn!(index, "retrying implicit remux as MKV");
                    output.set_extension("mkv");
                    result = self
                        .convert(
                            &input,
                            &output,
                            Conversion::Remux(MediaContainer::Mkv),
                            &local_options,
                            progress,
                        )
                        .await;
                }
                if let Err(error) = result {
                    if playlist && matches!(error, MediaError::ToolFailed { .. }) {
                        tracing::warn!(index, "skipping playlist item after conversion failure");
                        first_processing_error.get_or_insert(error);
                        continue;
                    }
                    return Err(error);
                }
                output
            } else {
                input
            };
            let title = titles_aligned
                .then(|| probe.playlist_entries.get(index as usize - 1))
                .flatten()
                .filter(|title| !title.is_empty())
                .unwrap_or(&probe.title);
            let templated;
            let title = if !options.filename_template.is_empty() && filename.is_none() {
                templated = format_media_filename(
                    &options.filename_template,
                    title,
                    None,
                    None,
                    None,
                    playlist.then(|| u32::try_from(index).ok()).flatten(),
                );
                &templated
            } else {
                title
            };
            let ext = extension(&staged);
            let name = if chapter == 0 {
                download_filename(
                    filename.as_deref(),
                    title,
                    &ext,
                    numbered.then_some((index, duplicate)),
                )?
            } else {
                let part = format!("{index:06}-{ordinal:06}-chapter-{chapter:06}.{ext}");
                sanitize_title_to_filename(filename.as_deref().unwrap_or(title), &part)?
            };
            let destination = destination(&save_dir, &name).await?;
            ready.push((staged, destination));
            published_items += usize::from(chapter == 0);
            missing_subtitles += usize::from(missing_requested_subtitle);
        }
        if ready.is_empty() {
            return Err(first_processing_error.unwrap_or(MediaError::NoMedia));
        }
        emit(progress, MediaProgressEvent::Phase(MediaPhase::Verifying)).await;
        for (staged, _) in &ready {
            self.verify_staged_media(staged).await?;
        }
        let paths = stage
            .publish(
                &ready,
                (!options.skip_download_mark).then_some(request.url.as_str()),
            )
            .await?;
        let completion_notice = if playlist {
            let expected = if media_count == indices.len() {
                selected_count.filter(|&count| count >= media_count as u64)
            } else {
                // The flat probe counts top-level entries, while these are leaf downloads.
                None
            };
            playlist_completion_notice(
                published_items,
                expected,
                download_failed || first_processing_error.is_some(),
                missing_subtitles,
            )
        } else {
            fallback_notice
        };
        Ok(DownloadOutcome {
            paths,
            completion_notice,
        })
    }

    async fn playlist_raw_conversion(
        &self,
        input: &Path,
    ) -> Result<Option<Conversion>, MediaError> {
        let ext = extension(input);
        if local_demuxer(input)? != "mov" {
            return Ok(None);
        }
        match self.actual_input_demuxer(input, "mov,mpegts").await {
            Some("mov") => Ok(None),
            Some("mpegts") => Ok(Some(Conversion::Remux(if ext == "m4a" {
                MediaContainer::M4a
            } else {
                MediaContainer::Mp4
            }))),
            _ => Err(MediaError::InvalidToolOutput {
                tool: if self.tools.ffprobe().is_some() {
                    "ffprobe"
                } else {
                    "ffmpeg"
                },
                kind: "unreadable staged media",
            }),
        }
    }

    async fn convert(
        &self,
        input: &Path,
        output: &Path,
        conversion: Conversion,
        options: &LocalMediaOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<(), MediaError> {
        if options.normalize_audio && conversion.container() == MediaContainer::Flac {
            // loudnorm can produce audio blocks larger than FLAC accepts.
            // Wave64 preserves the floating-point audio and reads it back in
            // bounded blocks, with room for PCM intermediates beyond 4 GiB.
            let pcm = output.with_extension("normalized.w64");
            let normalize = LocalMediaOptions {
                normalize_audio: true,
                ..LocalMediaOptions::default()
            };
            self.convert_once(
                input,
                &pcm,
                Conversion::PcmIntermediate,
                &normalize,
                progress,
            )
            .await?;
            let encode = LocalMediaOptions {
                normalize_audio: false,
                ..options.clone()
            };
            return self
                .convert_once(
                    &pcm,
                    output,
                    Conversion::Audio(AudioPreset::Flac),
                    &encode,
                    progress,
                )
                .await;
        }
        self.convert_once(input, output, conversion, options, progress)
            .await
    }

    async fn convert_once(
        &self,
        input: &Path,
        output: &Path,
        conversion: Conversion,
        options: &LocalMediaOptions,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<(), MediaError> {
        let input = canonical_input(input).await?;
        let by_extension = local_demuxer(&input)?;
        // yt-dlp can write HLS transport streams under a MOV or Matroska extension.
        let is_mpegts = match by_extension {
            "mpegts" => true,
            "mov" => self.detects_demuxer(&input, "mov,mpegts", "mpegts").await,
            "matroska" => {
                self.detects_demuxer(&input, "matroska,mpegts", "mpegts")
                    .await
            }
            _ => false,
        };
        let demuxer = if is_mpegts { "mpegts" } else { by_extension };
        let mut args = BuildFfmpegArgs::new();
        if is_mpegts {
            args.flag("-xerror");
            args.option("-abort_on", "empty_output");
        }
        args.input_with_demuxer(&input, is_mpegts)?;
        let container = conversion.container();
        if !options.subtitles.is_empty() && subtitle_codec(container).is_none() {
            return Err(MediaError::argument(
                "subtitle output container",
                container_extension(container),
            ));
        }
        for subtitle in &options.subtitles {
            validate_subtitle_language(&subtitle.language)?;
            let path = canonical_input(&subtitle.path).await?;
            if !matches!(extension(&path).as_str(), "srt" | "vtt" | "ass" | "ssa") {
                return Err(MediaError::argument(
                    "subtitle input",
                    path.to_string_lossy(),
                ));
            }
            args.input(&path)?;
        }
        if let Some(cover) = &options.cover_art {
            if !matches!(
                container,
                MediaContainer::Mp4
                    | MediaContainer::M4a
                    | MediaContainer::Mp3
                    | MediaContainer::Flac
                    | MediaContainer::Mkv
            ) {
                return Err(MediaError::argument(
                    "cover art output container",
                    container_extension(container),
                ));
            }
            let cover = canonical_input(cover).await?;
            args.cover_art(&cover, container)?;
        }
        let cover_video_index = if options.cover_art.is_some() && container == MediaContainer::Mp4 {
            match self.tools.ffprobe() {
                Some(ffprobe) => count_video_streams(ffprobe, &input, demuxer)
                    .await
                    .unwrap_or(1),
                None => 1,
            }
        } else {
            0
        };
        let copy_all_subtitles = demuxer == "matroska"
            && match container {
                MediaContainer::Mkv => extension(&input) != "webm",
                MediaContainer::Webm => extension(&input) == "webm",
                _ => false,
            };
        let subtitle_conversion = subtitle_codec(container).filter(|_| !copy_all_subtitles);
        let selected_subtitles = match (subtitle_conversion, self.tools.ffprobe()) {
            (Some(codec), Some(ffprobe)) => {
                text_subtitle_maps(ffprobe, &input, demuxer, codec).await
            }
            _ => None,
        };
        let try_all_subtitles = subtitle_conversion.is_some() && selected_subtitles.is_none();
        let embedded_subtitles = selected_subtitles.unwrap_or_else(|| {
            if copy_all_subtitles || (container == MediaContainer::Mp4 && demuxer == "mov") {
                vec![(None, "copy")]
            } else if let Some(codec) = subtitle_conversion {
                vec![(None, codec)]
            } else {
                Vec::new()
            }
        });
        let build_args = |mut args: BuildFfmpegArgs, embedded_subtitles: &[_]| {
            conversion.configure(&mut args, options, cover_video_index, embedded_subtitles);
            options.metadata.apply(&mut args)?;
            if options.normalize_audio {
                args = args.normalize_audio();
            }
            if matches!(conversion, Conversion::PcmIntermediate) {
                args.pcm_intermediate(output)
            } else {
                args.build(output, container)
            }
        };
        let ffmpeg_args = build_args(args.clone(), &embedded_subtitles)?;
        emit(
            progress,
            MediaProgressEvent::Remuxing(FfmpegProgress::default()),
        )
        .await;
        let result = self
            .run_ffmpeg_with_self_repair(&ffmpeg_args, output.parent(), progress)
            .await;
        if try_all_subtitles && matches!(result, Err(MediaError::ToolFailed { .. })) {
            // Unknown subtitle codecs can fail conversion. Keep external
            // subtitles when retrying without the embedded streams.
            let fallback = build_args(args, &[])?;
            return self
                .run_ffmpeg_with_self_repair(&fallback, output.parent(), progress)
                .await;
        }
        result
    }

    pub(crate) async fn run_ffmpeg_with_self_repair(
        &self,
        args: &[OsString],
        cwd: Option<&Path>,
        progress: Option<&Sender<MediaProgressEvent>>,
    ) -> Result<(), MediaError> {
        if self.tools.ffmpeg_binary_missing() && self.tools.is_managed_ffmpeg() {
            if let Some((repaired, _lease)) = self.tools.repair_managed_ffmpeg().await? {
                return run_streaming(repaired.ffmpeg(), "ffmpeg", args, cwd, progress).await;
            }
        }
        let first = run_streaming(self.tools.ffmpeg(), "ffmpeg", args, cwd, progress).await;
        if matches!(
            &first,
            Err(MediaError::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound
        ) && self.tools.is_managed_ffmpeg()
        {
            if let Some((repaired, _lease)) = self.tools.repair_managed_ffmpeg().await? {
                return run_streaming(repaired.ffmpeg(), "ffmpeg", args, cwd, progress).await;
            }
        }
        first
    }

    /// Validates that a staged media output file is non-empty, is not an HTML
    /// error page, and has either a recognized container header or valid media
    /// streams confirmed by `ffprobe`.
    pub(crate) async fn verify_staged_media(&self, path: &Path) -> Result<(), MediaError> {
        let metadata = fs::metadata(path)
            .await
            .map_err(|err| MediaError::io("inspect final media output", path, err))?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(MediaError::Stream(format!(
                "final media output is empty (0 bytes): {}",
                path.display()
            )));
        }
        let mut file = fs::File::open(path)
            .await
            .map_err(|err| MediaError::io("open final media output", path, err))?;
        let mut head = [0u8; 512];
        let read = file
            .read(&mut head)
            .await
            .map_err(|err| MediaError::io("read final media output", path, err))?;
        if read == 0 || crate::hls::is_html_error_payload(&head[..read]) {
            return Err(MediaError::Stream(
                "final media output is empty or contains an HTML error page".into(),
            ));
        }
        let header_err = match crate::hls::validate_media_container_header(path, &head[..read]) {
            Ok(()) => return Ok(()),
            Err(err) => err,
        };
        if let Some(ffprobe) = self.tools.ffprobe() {
            let mut cmd = command(&ffprobe.path, "ffprobe");
            cmd.args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-show_entries",
                "format=format_name:stream=codec_type:stream_disposition=attached_pic",
                "-of",
                "json",
                "--",
            ])
            .arg(sidecar_path(path)?);
            if let Some(output) = capture_ffprobe(cmd, ffprobe).await {
                if let Ok(data) = serde_json::from_slice::<serde_json::Value>(&output) {
                    if data["streams"].as_array().is_some_and(|streams| {
                        streams.iter().any(|stream| {
                            stream["codec_type"] == "audio"
                                || (stream["codec_type"] == "video"
                                    && stream["disposition"]["attached_pic"] != 1)
                        })
                    }) {
                        return Ok(());
                    }
                }
            }
            return Err(MediaError::Stream(format!(
                "final media output contains no valid audio or video tracks: {}",
                path.display()
            )));
        }
        Err(header_err)
    }

    async fn detects_demuxer(&self, input: &Path, whitelist: &'static str, name: &str) -> bool {
        self.actual_input_demuxer(input, whitelist).await == Some(name)
    }

    async fn actual_input_demuxer(
        &self,
        input: &Path,
        whitelist: &'static str,
    ) -> Option<&'static str> {
        let path = sidecar_path(input).ok()?;
        let Some(ffprobe) = self.tools.ffprobe() else {
            let ffmpeg = self.tools.ffmpeg();
            for demuxer in whitelist.split(',') {
                let mut cmd = command(&ffmpeg.path, "ffmpeg");
                cmd.args([
                    "-hide_banner",
                    "-nostdin",
                    "-v",
                    "error",
                    "-xerror",
                    "-protocol_whitelist",
                    "file",
                    "-format_whitelist",
                    demuxer,
                    "-i",
                ])
                .arg(&path)
                .args([
                    "-map",
                    "0:V?",
                    "-map",
                    "0:a?",
                    "-c",
                    "copy",
                    "-t",
                    "1",
                    "-abort_on",
                    "empty_output",
                    "-f",
                    "null",
                    "--",
                    "-",
                ]);
                if crate::toolchain::capture(
                    cmd,
                    &ffmpeg.path,
                    "ffmpeg",
                    std::time::Duration::from_secs(10),
                    64 * 1024,
                )
                .await
                .is_ok()
                {
                    return Some(demuxer);
                }
            }
            return None;
        };
        let mut cmd = command(&ffprobe.path, "ffprobe");
        // The whitelist is checked before reading the format header. In
        // particular, mislabeled HLS/concat inputs cannot open other files.
        cmd.args([
            "-v",
            "error",
            "-format_whitelist",
            whitelist,
            "-protocol_whitelist",
            "file",
            "-show_entries",
            "format=format_name:stream=codec_type:stream_disposition=attached_pic",
            "-of",
            "json",
            "--",
        ])
        .arg(path);
        let output = capture_ffprobe(cmd, ffprobe).await?;
        let data: serde_json::Value = serde_json::from_slice(&output).ok()?;
        if !data["streams"].as_array()?.iter().any(|stream| {
            stream["codec_type"] == "audio"
                || (stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1)
        }) {
            return None;
        }
        let demuxer = data["format"]["format_name"].as_str()?.split(',').next()?;
        whitelist.split(',').find(|name| *name == demuxer)
    }
}

impl LocalMediaOptions {
    fn requires_conversion(&self) -> bool {
        self.normalize_audio
            || !self.subtitles.is_empty()
            || self.cover_art.is_some()
            || !self.metadata.is_empty()
    }
}

struct LocalJob<'a> {
    input: &'a Path,
    filename: &'a str,
    conversion: Conversion,
    options: &'a LocalMediaOptions,
}

#[derive(Clone, Copy)]
enum Conversion {
    Remux(MediaContainer),
    Audio(AudioPreset),
    OriginalAudio(MediaContainer),
    PcmIntermediate,
}

impl Conversion {
    fn container(self) -> MediaContainer {
        match self {
            Self::Remux(container) | Self::OriginalAudio(container) => container,
            Self::Audio(preset) => audio_container(preset),
            Self::PcmIntermediate => MediaContainer::Wav,
        }
    }

    fn configure(
        self,
        args: &mut BuildFfmpegArgs,
        options: &LocalMediaOptions,
        cover_video_index: usize,
        embedded_subtitles: &[(Option<u64>, &'static str)],
    ) {
        let container = self.container();
        let cover = options.cover_art.is_some() && container != MediaContainer::Mkv;
        let subtitles = subtitle_codec(container);
        let video = subtitles.is_some() && !matches!(self, Self::OriginalAudio(_));
        if video {
            args.option("-map", "0:V?");
            args.option("-map", "0:a?");
        } else {
            args.option("-map", "0:a:0");
            if !cover {
                args.flag("-vn");
            }
        }
        if cover {
            args.option("-map", format!("{}:v:0", options.subtitles.len() + 1));
        }
        for i in 1..=options.subtitles.len() {
            args.option("-map", format!("{i}:s:0"));
        }
        for (stream, _) in embedded_subtitles {
            args.option(
                "-map",
                stream.map_or_else(|| "0:s?".to_owned(), |index| format!("0:{index}")),
            );
        }
        args.option("-c", "copy");
        match self {
            Self::Audio(preset) => configure_audio(args, preset),
            Self::Remux(_) | Self::OriginalAudio(_) if options.normalize_audio => {
                configure_normalized_remux_audio(args, container)
            }
            Self::Remux(_) | Self::OriginalAudio(_) => {}
            Self::PcmIntermediate => args.option("-c:a", "pcm_f64le"),
        }
        for (index, subtitle) in options.subtitles.iter().enumerate() {
            if let Some(codec) = subtitles {
                args.option(&format!("-c:s:{index}"), codec);
            }
            args.option(
                &format!("-metadata:s:s:{index}"),
                format!(
                    "language={}",
                    container_language(&subtitle.language, container)
                ),
            );
        }
        for (index, (stream, codec)) in embedded_subtitles.iter().enumerate() {
            if *codec != "copy" {
                if stream.is_some() {
                    args.option(&format!("-c:s:{}", options.subtitles.len() + index), *codec);
                } else {
                    args.option("-c:s", *codec);
                }
            }
        }
        if cover {
            args.option(
                &format!("-disposition:v:{cover_video_index}"),
                "attached_pic",
            );
        }
        if matches!(container, MediaContainer::Mp4 | MediaContainer::M4a) {
            args.option("-movflags", "+faststart");
        }
    }
}

async fn text_subtitle_maps(
    ffprobe: &ResolvedBinary,
    input: &Path,
    demuxer: &str,
    target_codec: &'static str,
) -> Option<Vec<(Option<u64>, &'static str)>> {
    let mut cmd = command(&ffprobe.path, "ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        demuxer,
        "-select_streams",
        "s",
        "-show_entries",
        "stream=index,codec_name",
        "-of",
        "json",
        "--",
    ])
    .arg(sidecar_path(input).ok()?);
    let output = capture_ffprobe(cmd, ffprobe).await?;
    let data: serde_json::Value = serde_json::from_slice(&output).ok()?;
    Some(
        data["streams"]
            .as_array()?
            .iter()
            .filter_map(|stream| {
                let codec = stream["codec_name"].as_str()?;
                let target = match codec {
                    "subrip" => "srt",
                    "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" | "eia_608"
                    | "jacosub" | "microdvd" | "mpl2" | "pjs" | "realtext" | "sami" | "stl"
                    | "subviewer" | "subviewer1" | "vplayer" => codec,
                    _ => return None,
                };
                let codec = if target == target_codec {
                    "copy"
                } else {
                    target_codec
                };
                Some((Some(stream["index"].as_u64()?), codec))
            })
            .collect(),
    )
}

async fn count_video_streams(
    ffprobe: &ResolvedBinary,
    input: &Path,
    demuxer: &str,
) -> Option<usize> {
    let mut cmd = command(&ffprobe.path, "ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-f",
        demuxer,
        "-select_streams",
        "V",
        "-show_entries",
        "stream=index",
        "-of",
        "csv=p=0",
        "--",
    ])
    .arg(sidecar_path(input).ok()?);
    let output = capture_ffprobe(cmd, ffprobe).await?;
    let count = String::from_utf8_lossy(&output)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    Some(count)
}

async fn capture_ffprobe(
    cmd: tokio::process::Command,
    ffprobe: &ResolvedBinary,
) -> Option<Vec<u8>> {
    crate::toolchain::capture(
        cmd,
        &ffprobe.path,
        "ffprobe",
        std::time::Duration::from_secs(10),
        64 * 1024,
    )
    .await
    .ok()
}

fn configure_normalized_remux_audio(args: &mut BuildFfmpegArgs, container: MediaContainer) {
    if let Some(preset) = preset_for_container(container) {
        configure_audio(args, preset);
    } else {
        args.option(
            "-c:a",
            if container == MediaContainer::Webm {
                "libopus"
            } else {
                "aac"
            },
        );
    }
}

fn configure_audio(args: &mut BuildFfmpegArgs, preset: AudioPreset) {
    match preset {
        AudioPreset::Original => {}
        AudioPreset::Mp3Vbr
        | AudioPreset::Mp3_320
        | AudioPreset::Mp3_256
        | AudioPreset::Mp3_192
        | AudioPreset::Mp3_128 => {
            args.option("-c:a", "libmp3lame");
            match preset {
                AudioPreset::Mp3Vbr => args.option("-q:a", "2"),
                AudioPreset::Mp3_320 => args.option("-b:a", "320k"),
                AudioPreset::Mp3_256 => args.option("-b:a", "256k"),
                AudioPreset::Mp3_192 => args.option("-b:a", "192k"),
                AudioPreset::Mp3_128 => args.option("-b:a", "128k"),
                _ => unreachable!(),
            }
            args.option("-id3v2_version", "3");
        }
        AudioPreset::M4aAac => {
            args.option("-c:a", "aac");
            args.option("-b:a", "256k");
        }
        AudioPreset::Opus => {
            args.option("-c:a", "libopus");
            args.option("-b:a", "160k");
        }
        AudioPreset::Flac => {
            args.option("-c:a", "flac");
            args.option("-compression_level", "5");
        }
        AudioPreset::Wav => args.option("-c:a", "pcm_s16le"),
    }
}

fn audio_container(preset: AudioPreset) -> MediaContainer {
    match preset {
        AudioPreset::Original => MediaContainer::M4a,
        AudioPreset::Mp3Vbr
        | AudioPreset::Mp3_320
        | AudioPreset::Mp3_256
        | AudioPreset::Mp3_192
        | AudioPreset::Mp3_128 => MediaContainer::Mp3,
        AudioPreset::M4aAac => MediaContainer::M4a,
        AudioPreset::Opus => MediaContainer::Opus,
        AudioPreset::Flac => MediaContainer::Flac,
        AudioPreset::Wav => MediaContainer::Wav,
    }
}

fn original_audio_container(path: &Path) -> MediaContainer {
    match extension(path).as_str() {
        "mp4" | "m4a" | "aac" | "mov" => MediaContainer::M4a,
        "mp3" => MediaContainer::Mp3,
        "flac" => MediaContainer::Flac,
        "opus" => MediaContainer::Opus,
        "wav" => MediaContainer::Wav,
        _ => MediaContainer::Mkv,
    }
}

fn select_format(
    mut builder: BuildYtDlpArgs,
    request: &AddMediaDownloadRequest,
    playlist: bool,
    preset: Option<AudioPreset>,
) -> Result<BuildYtDlpArgs, MediaError> {
    if request.strict_format
        && request
            .format_id
            .as_deref()
            .is_some_and(|id| id.contains('/'))
    {
        return Err(MediaError::argument(
            "strict format ID",
            "alternate selectors are unsupported",
        ));
    }
    if let Some(language) = &request.audio_language {
        builder = builder.audio_language(
            language,
            request.format_id.as_deref(),
            preset.is_some(),
            request.max_height,
        )?;
    } else if let Some(format) = request
        .format_id
        .as_deref()
        .or(preset.map(|_| "bestaudio/best"))
    {
        builder = builder.format(format)?;
    } else if playlist || request.max_height.is_some() {
        builder = builder.playlist_video(request.max_height)?;
    }
    Ok(builder)
}

fn preset_for_container(container: MediaContainer) -> Option<AudioPreset> {
    Some(match container {
        MediaContainer::Mp3 => AudioPreset::Mp3_320,
        MediaContainer::M4a => AudioPreset::M4aAac,
        MediaContainer::Opus => AudioPreset::Opus,
        MediaContainer::Flac => AudioPreset::Flac,
        MediaContainer::Wav => AudioPreset::Wav,
        _ => return None,
    })
}

fn download_audio_preset(
    request: &AddMediaDownloadRequest,
) -> Result<Option<AudioPreset>, MediaError> {
    if let (Some(preset), Some(container)) = (request.audio_only_preset, request.target_container) {
        if preset == AudioPreset::Original || audio_container(preset) != container {
            return Err(MediaError::argument(
                "audio preset output container",
                container_extension(container),
            ));
        }
    }
    Ok(request
        .audio_only_preset
        .or_else(|| request.target_container.and_then(preset_for_container)))
}

fn default_container(path: &Path) -> MediaContainer {
    match extension(path).as_str() {
        "mp4" => MediaContainer::Mp4,
        "m4a" => MediaContainer::M4a,
        "mp3" => MediaContainer::Mp3,
        "flac" => MediaContainer::Flac,
        "opus" => MediaContainer::Opus,
        "wav" => MediaContainer::Wav,
        "webm" => MediaContainer::Webm,
        _ => MediaContainer::Mkv,
    }
}

fn subtitle_codec(container: MediaContainer) -> Option<&'static str> {
    match container {
        MediaContainer::Mp4 => Some("mov_text"),
        MediaContainer::Mkv => Some("srt"),
        MediaContainer::Webm => Some("webvtt"),
        _ => None,
    }
}

fn container_language(language: &str, container: MediaContainer) -> String {
    if container == MediaContainer::Webm {
        return language.to_owned();
    }
    // ISO 639-2 identifiers for the common two-letter language codes returned by yt-dlp.
    let base = language
        .split(['-', '_'])
        .next()
        .unwrap_or(language)
        .to_ascii_lowercase();
    match base.as_str() {
        "ar" => "ara".to_owned(),
        "de" => "deu".to_owned(),
        "en" => "eng".to_owned(),
        "es" => "spa".to_owned(),
        "fr" => "fra".to_owned(),
        "hi" => "hin".to_owned(),
        "it" => "ita".to_owned(),
        "ja" => "jpn".to_owned(),
        "ko" => "kor".to_owned(),
        "pt" => "por".to_owned(),
        "ru" => "rus".to_owned(),
        "tr" => "tur".to_owned(),
        "uk" => "ukr".to_owned(),
        "zh" => "zho".to_owned(),
        other => other.to_owned(),
    }
}

impl MediaMetadata {
    fn values(&self) -> [(&'static str, Option<&str>); 4] {
        [
            ("title", self.title.as_deref()),
            ("artist", self.artist.as_deref()),
            ("album", self.album.as_deref()),
            ("comment", self.comment.as_deref()),
        ]
    }

    fn is_empty(&self) -> bool {
        self.values().iter().all(|(_, value)| value.is_none())
    }

    fn apply(&self, args: &mut BuildFfmpegArgs) -> Result<(), MediaError> {
        for (key, value) in self.values() {
            if let Some(value) = value {
                if value.len() > 4096 || value.chars().any(|ch| {
                    ch.is_control() || matches!(ch, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
                }) {
                    return Err(MediaError::argument("media metadata", key));
                }
                args.option("-metadata", format!("{key}={value}"));
            }
        }
        Ok(())
    }
}

pub(crate) async fn emit(progress: Option<&Sender<MediaProgressEvent>>, event: MediaProgressEvent) {
    if let Some(progress) = progress {
        let _ = progress.send(event).await;
    }
}

async fn emit_result(
    progress: Option<&Sender<MediaProgressEvent>>,
    result: Result<&[PathBuf], &MediaError>,
) {
    if progress.is_some() {
        let event = match result {
            Ok(paths) => MediaProgressEvent::Completed {
                paths: paths.to_vec(),
            },
            Err(err) => MediaProgressEvent::Failed {
                message: err.to_string(),
            },
        };
        emit(progress, event).await;
    }
}

async fn run_streaming(
    binary: &ResolvedBinary,
    tool: &'static str,
    args: &[OsString],
    cwd: Option<&Path>,
    progress: Option<&Sender<MediaProgressEvent>>,
) -> Result<(), MediaError> {
    run_streaming_with_startup_timeout(binary, tool, args, cwd, progress, None).await
}

async fn run_ytdlp_download(
    binary: &ResolvedBinary,
    builder: &BuildYtDlpArgs,
    url: &str,
    stage: &Stage,
    progress: Option<&Sender<MediaProgressEvent>>,
    runtime: &mut ExtractionRuntime<'_>,
) -> Result<(), MediaError> {
    let run = |runtime: &ExtractionRuntime<'_>| {
        let builder = builder.clone();
        let builder = match runtime.selected() {
            Some(runtime) => builder.js_runtime(runtime),
            None => Ok(builder),
        };
        let startup_timeout = runtime.startup_timeout();
        async move {
            let args = builder?.build(url)?;
            run_streaming_with_startup_timeout(
                binary,
                "yt-dlp",
                &args,
                Some(&stage.path),
                progress,
                startup_timeout,
            )
            .await
        }
    };
    let mut result = run(runtime).await;
    if runtime.needs_fallback()
        && result
            .as_ref()
            .is_err_and(crate::jsruntime::is_runtime_error)
    {
        match stage.downloaded_items().await {
            Ok(_) => {}
            Err(MediaError::NoMedia) => {
                if let Err(error) = &result {
                    runtime.record_failure(error);
                }
                if runtime.enable_fallback().await {
                    result = run(runtime).await;
                }
            }
            Err(error) => return Err(error),
        }
    }
    if let Err(error) = &result {
        runtime.record_failure(error);
    }
    result
}

async fn run_streaming_with_startup_timeout(
    binary: &ResolvedBinary,
    tool: &'static str,
    args: &[OsString],
    cwd: Option<&Path>,
    progress: Option<&Sender<MediaProgressEvent>>,
    startup_timeout: Option<Duration>,
) -> Result<(), MediaError> {
    let mut cmd = command(&binary.path, tool);
    cmd.args(args);
    if let Some(cwd) = cwd {
        cmd.current_dir(sidecar_path(cwd)?);
    }
    let mut child = spawn_sidecar(&mut cmd)
        .map_err(|err| MediaError::io("start sidecar", &binary.path, err))?;
    let stdout = child.child.stdout.take().expect("stdout is piped");
    let stderr = child.child.stderr.take().expect("stderr is piped");
    let mut parser = FfmpegProgressParser::default();
    let updated = Notify::new();
    let receiving = std::sync::atomic::AtomicBool::new(false);
    let merging = std::sync::atomic::AtomicBool::new(tool != "yt-dlp");
    let last = std::sync::Mutex::new((0u64, 0u64, None));
    use std::sync::atomic::Ordering::Relaxed;
    let report = |event| {
        let mut last = last.lock().unwrap();
        let (last_bytes, last_time, last_download) = &mut *last;
        let advanced = match &event {
            Some(
                MediaProgressEvent::Downloading(sample)
                | MediaProgressEvent::PlaylistDownloading {
                    progress: sample, ..
                },
            ) => {
                let download = match &event {
                    Some(MediaProgressEvent::PlaylistDownloading {
                        playlist_index,
                        format_id,
                        ..
                    }) => Some((*playlist_index, format_id.clone())),
                    _ => None,
                };
                if std::mem::replace(last_download, download.clone()) != download {
                    *last_bytes = 0;
                }
                merging.store(false, Relaxed);
                let bytes = sample.downloaded_bytes;
                let advanced = bytes > *last_bytes;
                if advanced {
                    *last_bytes = bytes;
                    receiving.store(true, Relaxed);
                }
                advanced
            }
            Some(MediaProgressEvent::Phase(MediaPhase::Merging)) => !merging.swap(true, Relaxed),
            Some(MediaProgressEvent::Remuxing(sample)) => {
                let time = sample.out_time_micros.unwrap_or(0);
                let bytes = sample.total_bytes.unwrap_or(0);
                let advanced = time > *last_time || bytes > *last_bytes;
                *last_time = (*last_time).max(time);
                *last_bytes = (*last_bytes).max(bytes);
                advanced
            }
            _ => false,
        };
        if advanced {
            updated.notify_one();
        }
        send_sample(progress, event);
    };
    let running = async {
        tokio::try_join!(
            read_progress(stdout, false, |line| {
                let event = if tool == "yt-dlp" {
                    parse_sidecar_progress(line)
                } else {
                    parser.push_line(line).map(MediaProgressEvent::Remuxing)
                };
                report(event);
            }),
            read_progress(stderr, true, |line| {
                if tool == "yt-dlp" {
                    report(parse_sidecar_progress(line));
                }
            }),
            child.wait(),
        )
    };
    tokio::pin!(running);
    let result = loop {
        let timeout = if merging.load(Relaxed) {
            Duration::from_secs(180)
        } else if receiving.load(Relaxed) {
            Duration::from_secs(90)
        } else {
            startup_timeout.unwrap_or(Duration::from_secs(45))
        };
        tokio::select! {
            biased;
            result = &mut running => break result,
            () = updated.notified() => {},
            () = tokio::time::sleep(timeout) => return Err(MediaError::Timeout { tool, timeout }),
        }
    };
    let (_, stderr, status) =
        result.map_err(|err| MediaError::io("stream sidecar output", &binary.path, err))?;
    if status.success() {
        Ok(())
    } else {
        Err(MediaError::tool_failed(tool, status, stderr))
    }
}

fn parse_sidecar_progress(line: &str) -> Option<MediaProgressEvent> {
    if line.starts_with("SLIPSTREAM_POSTPROCESS:") {
        Some(MediaProgressEvent::Phase(MediaPhase::Merging))
    } else {
        parse_ytdlp_progress_event(line)
    }
}

fn send_sample(progress: Option<&Sender<MediaProgressEvent>>, event: Option<MediaProgressEvent>) {
    if let (Some(progress), Some(event)) = (progress, event) {
        let _ = progress.try_send(event);
    }
}

async fn read_progress(
    mut pipe: impl AsyncRead + Unpin,
    keep_tail: bool,
    mut process_line: impl FnMut(&str),
) -> io::Result<String> {
    const LIMIT: usize = 8192;
    let mut buffer = [0_u8; LIMIT];
    let mut line = Vec::new();
    let mut tail = Vec::new();
    let mut oversized = false;
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        if keep_tail {
            let overflow = (tail.len() + count).saturating_sub(LIMIT);
            tail.drain(..overflow);
            tail.extend_from_slice(&buffer[..count]);
        }
        for chunk in buffer[..count].split_inclusive(|byte| *byte == b'\n') {
            oversized |= line.len() + chunk.len() > LIMIT;
            if !oversized {
                line.extend_from_slice(chunk);
            }
            if chunk.ends_with(b"\n") {
                if !oversized {
                    process_line(&String::from_utf8_lossy(&line));
                }
                line.clear();
                oversized = false;
            }
        }
    }
    if !oversized && !line.is_empty() {
        process_line(&String::from_utf8_lossy(&line));
    }
    Ok(String::from_utf8_lossy(&tail).trim().to_owned())
}

pub(crate) async fn canonical_save_dir(path: &Path, create: bool) -> Result<PathBuf, MediaError> {
    if path.as_os_str().is_empty() {
        return Err(slipstream_protocol::PathSecurityError::Empty.into());
    }
    validate_local_path(&path.join(".slipstream-save-dir"))?;
    if create {
        fs::create_dir_all(path)
            .await
            .map_err(|err| MediaError::io("create save directory", path, err))?;
    }
    let directory = fs::canonicalize(path)
        .await
        .map_err(|err| MediaError::io("resolve save directory", path, err))?;
    validate_local_path(&directory.join(".slipstream-save-dir"))?;
    if !directory.is_dir() {
        return Err(MediaError::argument(
            "save directory",
            path.to_string_lossy(),
        ));
    }
    Ok(directory)
}

async fn canonical_input(path: &Path) -> Result<PathBuf, MediaError> {
    validate_local_path(path)?;
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|err| MediaError::io("inspect media input", path, err))?;
    if !is_regular_file(&metadata) {
        return Err(MediaError::argument(
            "regular local media file",
            path.to_string_lossy(),
        ));
    }
    let canonical = fs::canonicalize(path)
        .await
        .map_err(|err| MediaError::io("resolve media input", path, err))?;
    validate_local_path(&canonical)?;
    Ok(canonical)
}

async fn destination(save_dir: &Path, name: &str) -> Result<PathBuf, MediaError> {
    let name = sanitize_filename(name)?;
    validate_filename(&name)?;
    let path = safe_join_under(save_dir, &name)?;
    check_destination(save_dir, &path).await?;
    Ok(path)
}

async fn check_destination(save_dir: &Path, path: &Path) -> Result<(), MediaError> {
    let parent = path
        .parent()
        .ok_or(slipstream_protocol::PathSecurityError::EscapesBaseDir)?;
    let resolved = fs::canonicalize(parent)
        .await
        .map_err(|err| MediaError::io("resolve output directory", parent, err))?;
    if resolved != save_dir || !path.starts_with(save_dir) || path == save_dir {
        return Err(slipstream_protocol::PathSecurityError::EscapesBaseDir.into());
    }
    match fs::symlink_metadata(path).await {
        Ok(_) => Err(MediaError::DestinationExists(path.to_owned())),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(MediaError::io("inspect destination", path, err)),
    }
}

fn prevalidate_download_filename(
    raw_filename: Option<&str>,
    preset: Option<AudioPreset>,
    target_container: Option<MediaContainer>,
    playlist: bool,
) -> Result<Option<String>, MediaError> {
    let Some(raw) = raw_filename else {
        return Ok(None);
    };
    let sanitized = sanitize_filename(raw)?;
    validate_filename(&sanitized)?;
    let precheck_ext = preset
        .map(|p| container_extension(audio_container(p)))
        .or_else(|| target_container.map(container_extension))
        .unwrap_or("webm");
    download_filename(
        Some(&sanitized),
        "download",
        precheck_ext,
        playlist.then_some((1, None)),
    )?;
    Ok(Some(sanitized))
}

fn validate_probe_matches_mode(
    playlist: bool,
    probe: &MediaProbeResult,
    url: &str,
) -> Result<(), MediaError> {
    if playlist != probe.is_playlist {
        return Err(MediaError::argument(
            if playlist {
                "playlist mode requires a playlist URL"
            } else {
                "playlist URL requires playlist mode"
            },
            url,
        ));
    }
    Ok(())
}

fn playlist_selection_count(count: Option<u32>, selection: Option<&str>) -> Option<u64> {
    let count = u64::from(count?);
    let Some(selection) = selection else {
        return Some(count);
    };
    // The selector was validated before launching yt-dlp. Merge overlapping
    // ranges and clip them to the probed playlist, without expanding them.
    let mut ranges: Vec<_> = selection
        .split(',')
        .filter_map(|part| {
            let (first, last) = part.split_once('-').unwrap_or((part, part));
            let (first, last): (u64, u64) = (first.parse().ok()?, last.parse().ok()?);
            Some((first, last.min(count)))
        })
        .collect();
    ranges.sort_unstable();
    let mut end = 0;
    let mut selected = 0;
    for (first, last) in ranges {
        let first = first.max(end + 1);
        if first <= last {
            selected += last - first + 1;
            end = last;
        }
    }
    Some(selected)
}

fn playlist_completion_notice(
    downloaded: usize,
    expected: Option<u64>,
    skipped_items: bool,
    missing_subtitles: usize,
) -> Option<String> {
    let mut notices = Vec::new();
    if let Some(expected) = expected.filter(|&expected| expected > downloaded as u64) {
        let skipped = expected - downloaded as u64;
        notices.push(format!(
            "{downloaded} of {expected} videos downloaded ({skipped} skipped)."
        ));
    } else if skipped_items {
        let noun = if downloaded == 1 { "video" } else { "videos" };
        notices.push(format!(
            "{downloaded} {noun} downloaded. Some playlist items were skipped or reported errors."
        ));
    }
    if missing_subtitles > 0 {
        let noun = if missing_subtitles == 1 {
            "video"
        } else {
            "videos"
        };
        notices.push(format!(
            "Requested subtitles were unavailable for {missing_subtitles} downloaded {noun}."
        ));
    }
    (!notices.is_empty()).then(|| notices.join(" "))
}

fn is_known_media_extension(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4"
            | "mkv"
            | "webm"
            | "mp3"
            | "m4a"
            | "flac"
            | "opus"
            | "wav"
            | "mov"
            | "avi"
            | "ogg"
            | "ts"
    )
}

fn download_filename(
    filename: Option<&str>,
    title: &str,
    ext: &str,
    numbering: Option<(u64, Option<u64>)>,
) -> Result<String, MediaError> {
    if let Some((index, duplicate)) = numbering {
        let base = filename
            .map(|filename| {
                let path = Path::new(filename);
                match path.extension().and_then(|e| e.to_str()) {
                    Some(existing) if is_known_media_extension(existing) => path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or(filename),
                    _ => filename,
                }
            })
            .unwrap_or(title);
        // Reserve room for the per-item suffix even when the title reaches the filename length cap.
        let tail = match duplicate {
            Some(ordinal) => format!("{index:06}-{ordinal:06}.{ext}"),
            None => format!("{index:06}.{ext}"),
        };
        let mut safe = sanitize_title_to_filename(base, &tail)?;
        let insert = safe.len() - tail.len() - 1;
        safe.replace_range(insert..=insert, "-");
        return Ok(safe);
    }
    match filename {
        Some(name) => {
            let path = Path::new(name);
            match path.extension().and_then(|existing| existing.to_str()) {
                Some(existing) if existing.eq_ignore_ascii_case(ext) => Ok(name.to_owned()),
                Some(existing) if is_known_media_extension(existing) => {
                    let replaced = path.with_extension(ext);
                    let candidate = replaced
                        .to_str()
                        .ok_or_else(|| MediaError::argument("download filename", name))?;
                    sanitize_filename(candidate).map_err(Into::into)
                }
                _ => sanitize_filename(&format!("{name}.{ext}")).map_err(Into::into),
            }
        }
        None => sanitize_title_to_filename(title, ext).map_err(Into::into),
    }
}

struct Stage {
    root: PathBuf,
    path: PathBuf,
}

#[derive(Default)]
struct DownloadedItem {
    media: Option<PathBuf>,
    cover: Option<PathBuf>,
    subtitles: BTreeMap<String, PathBuf>,
}

fn stage_number(value: &str) -> Option<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|&number| number > 0 && value.bytes().all(|byte| byte.is_ascii_digit()))
}

impl Stage {
    async fn create(root: &Path) -> Result<Self, MediaError> {
        let path = safe_join_under(root, &format!(".slipstream-{}", Uuid::new_v4()))?;
        // The guard owns the directory as soon as it exists, including on cancellation.
        std::fs::create_dir(&path)
            .map_err(|err| MediaError::io("create media staging directory", &path, err))?;
        let stage = Self {
            root: root.to_owned(),
            path,
        };
        stage.check().await?;
        Ok(stage)
    }

    async fn check(&self) -> Result<(), MediaError> {
        let metadata = fs::symlink_metadata(&self.path)
            .await
            .map_err(|err| MediaError::io("inspect media staging directory", &self.path, err))?;
        let resolved = fs::canonicalize(&self.path)
            .await
            .map_err(|err| MediaError::io("resolve media staging directory", &self.path, err))?;
        if !metadata.is_dir()
            || is_reparse_point(&metadata)
            || resolved != self.path
            || resolved.parent() != Some(self.root.as_path())
        {
            return Err(slipstream_protocol::PathSecurityError::EscapesBaseDir.into());
        }
        Ok(())
    }

    async fn clear_failed_attempt(&self) -> Result<(), MediaError> {
        self.check().await?;
        let clear = async {
            let mut entries = fs::read_dir(&self.path).await?;
            while let Some(entry) = entries.next_entry().await? {
                fs::remove_file(entry.path()).await?;
            }
            Ok(())
        };
        clear
            .await
            .map_err(|err| MediaError::io("clear files from failed download", &self.path, err))
    }

    // Keys are (download ordinal, playlist index, chapter), with zero for the main file.
    async fn downloaded_items(
        &self,
    ) -> Result<BTreeMap<(u64, u64, u64), DownloadedItem>, MediaError> {
        self.check().await?;
        let mut entries = fs::read_dir(&self.path)
            .await
            .map_err(|err| MediaError::io("read downloaded media", &self.path, err))?;
        let mut items = BTreeMap::<_, DownloadedItem>::new();
        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|err| MediaError::io("read staged entry", &self.path, err))?
        {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some((stem, suffix)) = name
                .strip_prefix("media-")
                .and_then(|rest| rest.split_once('.'))
            else {
                continue;
            };
            let (stem, chapter) = match stem.split_once("-chapter-") {
                Some((stem, chapter)) => match stage_number(chapter) {
                    Some(chapter) => (stem, chapter),
                    None => continue,
                },
                None => (stem, 0),
            };
            let (index, ordinal) = stem.split_once('-').unwrap_or((stem, stem));
            let (Some(index), Some(ordinal)) = (stage_number(index), stage_number(ordinal)) else {
                continue;
            };
            if suffix.rsplit_once('.').is_some_and(|(stem, _)| {
                stem.split('.').any(|part| {
                    part == "temp"
                        || part.strip_prefix('f').is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
                        })
                })
            }) {
                continue;
            }
            validate_safe_filename_component(name)?;
            let key = (ordinal, index, chapter);
            let path = entry.path();
            match suffix {
                "jpg" | "jpeg" | "png" | "webp" => {
                    set_unique(&mut items.entry(key).or_default().cover, path)?;
                }
                _ if suffix.ends_with(".srt") || suffix.ends_with(".vtt") => {
                    let (lang, _) = suffix
                        .rsplit_once('.')
                        .expect("subtitle suffix includes a dot");
                    validate_subtitle_language(lang)?;
                    let subtitles = &mut items.entry(key).or_default().subtitles;
                    if subtitles.insert(lang.to_owned(), path).is_some() {
                        return Err(MediaError::InvalidToolOutput {
                            tool: "yt-dlp",
                            kind: "duplicate subtitle",
                        });
                    }
                }
                _ if !suffix.contains('.')
                    && local_demuxer(&path).is_ok_and(|demuxer| {
                        !matches!(
                            demuxer,
                            "srt" | "webvtt" | "ass" | "jpeg_pipe" | "png_pipe" | "webp_pipe"
                        )
                    }) =>
                {
                    let metadata = fs::symlink_metadata(&path)
                        .await
                        .map_err(|err| MediaError::io("inspect downloaded media", &path, err))?;
                    if !is_regular_file(&metadata) {
                        return Err(MediaError::argument(
                            "regular downloaded media file",
                            path.to_string_lossy(),
                        ));
                    }
                    if metadata.len() == 0 {
                        continue;
                    }
                    set_unique(&mut items.entry(key).or_default().media, path)?;
                }
                _ => {}
            }
        }
        items.retain(|_, item| item.media.is_some());
        if items.is_empty() {
            return Err(MediaError::NoMedia);
        }
        Ok(items)
    }

    async fn publish(
        &self,
        files: &[(PathBuf, PathBuf)],
        source_url: Option<&str>,
    ) -> Result<Vec<PathBuf>, MediaError> {
        self.check().await?;
        for (source, destination) in files {
            let metadata = fs::symlink_metadata(source)
                .await
                .map_err(|err| MediaError::io("inspect staged output", source, err))?;
            if !is_regular_file(&metadata)
                || metadata.len() == 0
                || source.parent() != Some(self.path.as_path())
            {
                return Err(MediaError::argument(
                    "staged output file",
                    source.to_string_lossy(),
                ));
            }
            check_destination(&self.root, destination).await?;
            if let Some(url) = source_url {
                write_mark_of_the_web(source, url)?;
            }
        }

        let mut published = Vec::with_capacity(files.len());
        for (source, destination) in files {
            if let Err(err) = crate::motw::publish_staged_file_async(source, destination).await {
                let source = match err.kind() {
                    io::ErrorKind::AlreadyExists => {
                        MediaError::DestinationExists(destination.clone())
                    }
                    _ => MediaError::io("publish staged file", destination, err),
                };
                return Err(if published.is_empty() {
                    source
                } else {
                    MediaError::PartialPublish {
                        published,
                        source: Box::new(source),
                    }
                });
            }
            published.push(destination.clone());
        }
        Ok(published)
    }
}

fn is_format_unavailable_error(error: &MediaError) -> bool {
    matches!(
        error,
        MediaError::ToolFailed { tool: "yt-dlp", stderr, .. }
            if stderr.lines().any(|line| {
                let lower = line.to_ascii_lowercase();
                lower.contains("requested format is not available")
                    || lower.contains("requested format not available")
            })
    )
}

fn set_unique(slot: &mut Option<PathBuf>, path: PathBuf) -> Result<(), MediaError> {
    if slot.replace(path).is_some() {
        return Err(MediaError::InvalidToolOutput {
            tool: "yt-dlp",
            kind: "duplicate staged file",
        });
    }
    Ok(())
}

impl Drop for Stage {
    fn drop(&mut self) {
        if self.path.parent() == Some(self.root.as_path())
            && std::fs::canonicalize(&self.path).is_ok_and(|current| current == self.path)
            && std::fs::symlink_metadata(&self.path)
                .is_ok_and(|meta| meta.is_dir() && !is_reparse_point(&meta))
        {
            if let Err(err) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(path = ?self.path, error = %err, "could not remove media staging directory");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase4_formats_safe_media_filename_stems() {
        assert_eq!(
            format_media_filename(
                "{index} - {title} - {uploader} [{date} {id}]",
                "A/B",
                Some("name:one"),
                Some("20261128"),
                Some("abc"),
                Some(2)
            ),
            "2 - A_B - name_one [20261128 abc]"
        );
        assert_eq!(
            format_media_filename("", "CON", None, None, None, None),
            "_CON"
        );
        assert_eq!(
            format_media_filename("{title}-{id}", "{id}", None, None, Some("actual"), None),
            "{id}-actual"
        );
        let stem = format_media_filename("{title}", &"é".repeat(200), None, None, None, None);
        validate_safe_filename_component(&stem).unwrap();
    }
    use crate::{parse_ytdlp_probe_json, test_support::RetryTool, ToolchainConfig};

    #[tokio::test]
    async fn download_retries_only_when_the_default_extractor_needs_javascript() {
        let tool = RetryTool::build().await;
        let node = tool.runtime_dir("node", "v24.0.0");
        let binary = ResolvedBinary {
            path: tool.executable(),
            version: "fixture".into(),
            sha256: String::new(),
        };
        let root = fs::canonicalize(&tool.root).await.unwrap();
        for (case, expected) in [
            ("runtime-fast", "default\n"),
            ("runtime-download", "default\nnode\n"),
        ] {
            let url = format!("https://www.youtube.com/{case}");
            let stage = Stage::create(&root).await.unwrap();
            let mut runtime =
                ExtractionRuntime::with_directories(true, None, None, false, vec![node.clone()])
                    .await
                    .unwrap();
            run_ytdlp_download(
                &binary,
                &BuildYtDlpArgs::download(false),
                &url,
                &stage,
                None,
                &mut runtime,
            )
            .await
            .unwrap();
            assert_eq!(tool.attempts(case), expected);
            assert_eq!(stage.downloaded_items().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn playlist_pipeline_passes_the_height_cap_and_publishes_both_selected_items() {
        let tool = RetryTool::build().await;
        let tools = MediaToolchain::discover(ToolchainConfig {
            ytdlp_path: Some(tool.executable()),
            ffmpeg_path: Some(tool.executable()),
            ffprobe_path: Some(tool.executable()),
            ..Default::default()
        })
        .await
        .unwrap();
        let url = "https://example.com/playlist-cap-fixture";
        let probe = parse_ytdlp_probe_json(
            r#"{"title":"Playlist","entries":[{"title":"One"},{"title":"Two"},{"title":"Three"}]}"#,
            url,
        )
        .unwrap();
        let pipeline = MediaPipeline::new(tools, tool.root.join("downloads"));
        let paths = pipeline
            .download(
                &AddMediaDownloadRequest {
                    url: url.into(),
                    download_playlist: true,
                    playlist_items: Some("1-2".into()),
                    max_height: Some(360),
                    ..Default::default()
                },
                &DownloadOptions {
                    pre_probe: Some(probe),
                    skip_download_mark: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(paths.len(), 2);
        assert_eq!(fs::read_to_string(&paths[0]).await.unwrap(), "item one");
        assert_eq!(fs::read_to_string(&paths[1]).await.unwrap(), "item two");
    }

    #[tokio::test]
    #[ignore = "requires live YouTube access and locally installed media helpers"]
    async fn live_youtube_video_and_two_playlist_items_at_360p() {
        let bin = std::env::var_os("SLIPSTREAM_SMOKE_BIN_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(|directory| PathBuf::from(directory).join("SlipStream").join("bin"))
            });
        let installed = |name: &str| {
            bin.as_ref()
                .map(|bin| bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX)))
                .filter(|path| path.is_file())
        };
        let media_tools = MediaToolchain::discover(ToolchainConfig {
            ytdlp_path: installed("yt-dlp"),
            ffmpeg_path: installed("ffmpeg"),
            ffprobe_path: installed("ffprobe"),
            ..Default::default()
        })
        .await
        .unwrap();
        let ffprobe = media_tools.ffprobe().cloned().expect("FFprobe is required");
        let temp = fs::canonicalize(std::env::temp_dir()).await.unwrap();
        let work = Stage::create(&temp).await.unwrap();
        let pipeline = MediaPipeline::new(media_tools, &work.path);
        let playlist = std::env::var("SLIPSTREAM_SMOKE_PLAYLIST_URL").unwrap_or_else(|_| {
            "https://www.youtube.com/playlist?list=UUz75RVbH8q2jdBJ4SnwuZZQ".into()
        });
        for (url, items, expected) in [
            ("https://www.youtube.com/watch?v=jNQXAC9IVRw", None, 1),
            (playlist.as_str(), Some("1-2"), 2),
        ] {
            let files = tokio::time::timeout(
                Duration::from_secs(240),
                pipeline.download(
                    &AddMediaDownloadRequest {
                        url: url.into(),
                        download_playlist: items.is_some(),
                        playlist_items: items.map(str::to_owned),
                        max_height: Some(360),
                        target_container: Some(MediaContainer::Mp4),
                        ..Default::default()
                    },
                    &DownloadOptions {
                        cache_dir: Some(work.path.join("cache")),
                        skip_download_mark: true,
                        ..Default::default()
                    },
                    None,
                ),
            )
            .await
            .expect("live download exceeded four minutes")
            .unwrap();
            assert_eq!(files.len(), expected);
            for file in files {
                assert!(fs::metadata(&file).await.unwrap().len() > 0);
                let mut cmd = command(&ffprobe.path, "ffprobe");
                cmd.args([
                    "-v",
                    "error",
                    "-select_streams",
                    "v:0",
                    "-show_entries",
                    "stream=height",
                    "-of",
                    "csv=p=0",
                    "--",
                ])
                .arg(sidecar_path(&file).unwrap());
                let output = crate::toolchain::capture(
                    cmd,
                    &ffprobe.path,
                    "ffprobe",
                    Duration::from_secs(15),
                    4096,
                )
                .await
                .unwrap();
                let height: u32 = std::str::from_utf8(&output)
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                assert!(
                    (1..=360).contains(&height),
                    "{} is {height}p",
                    file.display()
                );
            }
        }
    }

    #[tokio::test]
    async fn ipv4_preserves_staging_and_format_fallback_cleans_and_discloses_quality() {
        let tool = RetryTool::build().await;
        let tools = MediaToolchain::discover(ToolchainConfig {
            ytdlp_path: Some(tool.executable()),
            ffmpeg_path: Some(tool.executable()),
            ffprobe_path: Some(tool.executable()),
            ..ToolchainConfig::default()
        })
        .await
        .unwrap();
        let pipeline = MediaPipeline::new(tools, tool.root.join("downloads"));
        for (case, expected_stderr) in [
            ("download-retry", None),
            ("download-playlist", Some("403: Forbidden")),
            ("download-partial", None),
            ("download-fallback", None),
            ("download-strict", Some("Requested format is not available")),
            ("download-youtube", None),
            ("download-non-403", Some("HTTP Error 404")),
        ] {
            let host = if case == "download-youtube" {
                "www.youtube.com"
            } else {
                "example.com"
            };
            let url = format!("https://{host}/{case}");
            let playlist = case == "download-playlist";
            let probe_json = if playlist {
                r#"{"title":"Fixture playlist","entries":[{"title":"Fixture video"}]}"#
            } else {
                r#"{"title":"Fixture video"}"#
            };
            let mut request: AddMediaDownloadRequest = serde_json::from_value(serde_json::json!({
                "url": url,
                "filename": format!("{case}.mp4"),
                "download_playlist": playlist,
                "embed_subtitles_langs": [],
                "lossless_remux": false,
                "normalize_audio": false,
                "headers": {"referer": "https://example.com/watch"},
            }))
            .unwrap();
            if matches!(case, "download-non-403" | "download-youtube") {
                request
                    .headers
                    .insert("user-agent".into(), "Fixture browser".into());
            }
            if matches!(case, "download-fallback" | "download-strict") {
                request.format_id = Some("137+140".into());
                request.strict_format = case == "download-strict";
            }
            let options = DownloadOptions {
                pre_probe: Some(parse_ytdlp_probe_json(probe_json, &request.url).unwrap()),
                ..DownloadOptions::default()
            };
            let result = pipeline
                .download_with_summary(&request, &options, None)
                .await;
            if let Some(expected_stderr) = expected_stderr {
                assert!(
                    matches!(
                        result.unwrap_err(),
                        MediaError::ToolFailed { tool: "yt-dlp", stderr, .. }
                            if stderr.contains(expected_stderr)
                    ),
                    "{case}"
                );
                assert_eq!(tool.attempts(case), "default\n", "{case}");
            } else {
                let DownloadOutcome {
                    paths,
                    completion_notice,
                } = result.unwrap();
                assert_eq!(completion_notice.as_deref(), (case == "download-fallback").then_some(
                    "Requested format 137+140 was unavailable. Downloaded fallback quality instead."
                ));
                assert_eq!(paths.len(), 1);
                assert_eq!(
                    fs::read_to_string(&paths[0]).await.unwrap(),
                    "fixture output"
                );
                let attempts = match case {
                    "download-fallback" => "default\nfallback\n",
                    "download-youtube" => "default\n",
                    _ => "default\nipv4\n",
                };
                assert_eq!(tool.attempts(case), attempts, "{case}");
            }
        }
    }

    #[tokio::test]
    async fn merge_failure_emits_verifiable_progress_without_completion() {
        let tool = RetryTool::build().await;
        let tools = MediaToolchain::discover(ToolchainConfig {
            ytdlp_path: Some(tool.executable()),
            ffmpeg_path: Some(tool.executable()),
            ffprobe_path: Some(tool.executable()),
            ..Default::default()
        })
        .await
        .unwrap();
        let downloads = tool.root.join("downloads");
        let pipeline = MediaPipeline::new(tools, &downloads);
        let url = "https://example.com/phase3-merging-failure";
        let (progress, mut events) = tokio::sync::mpsc::channel(16);
        let result = pipeline
            .download(
                &AddMediaDownloadRequest {
                    url: url.into(),
                    ..Default::default()
                },
                &DownloadOptions::default(),
                Some(&progress),
            )
            .await;
        assert!(result.is_err());
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(events.contains(&MediaProgressEvent::Phase(MediaPhase::Merging)));
        assert!(events.iter().any(|event| matches!(event,
            MediaProgressEvent::Downloading(sample) if sample.percent() == Some(99.0)
        )));
        assert!(matches!(
            events.last(),
            Some(MediaProgressEvent::Failed { .. })
        ));
        assert!(events.iter().all(|event| !matches!(
            event,
            MediaProgressEvent::Completed { .. }
                | MediaProgressEvent::Phase(MediaPhase::Completed | MediaPhase::Verifying)
        )));
        assert!(fs::read_dir(downloads)
            .await
            .unwrap()
            .next_entry()
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn nested_playlist_indices_keep_separate_media_and_sidecars() {
        let root = fs::canonicalize(std::env::temp_dir()).await.unwrap();
        let stage = Stage::create(&root).await.unwrap();
        for (name, bytes) in [
            ("media-000001-000001.mp4", "first"),
            ("media-000001-000002.mp4", "second"),
            ("media-000001-000001.en.srt", "first subtitle"),
            ("media-000001-000002.en.srt", "second subtitle"),
            ("media-000001-000002.png", "second cover"),
            ("media-000001-000003.mp4.part", "unfinished"),
            ("media-000001-000003.f137.mp4", "unmerged video"),
            (
                "media-000001-000003.temp.mp4",
                "failed postprocessing output",
            ),
            ("media-000001-000001.f137.vtt", "intermediate subtitle"),
            ("media-000001-000002.temp.srt", "intermediate subtitle"),
            ("media-000001-+00004.mp4", "invalid ordinal"),
        ] {
            fs::write(stage.path.join(name), bytes).await.unwrap();
        }
        let items = stage.downloaded_items().await.unwrap();
        assert_eq!(
            items.keys().copied().collect::<Vec<_>>(),
            [(1, 1, 0), (2, 1, 0)]
        );
        for ((ordinal, index), expected) in [((1, 1), "first"), ((2, 1), "second")] {
            let item = &items[&(ordinal, index, 0)];
            assert_eq!(
                fs::read_to_string(item.media.as_ref().unwrap())
                    .await
                    .unwrap(),
                expected
            );
            assert_eq!(
                fs::read_to_string(&item.subtitles["en"]).await.unwrap(),
                format!("{expected} subtitle")
            );
            assert_eq!(item.subtitles.len(), 1);
        }
        assert!(items[&(1, 1, 0)].cover.is_none());
        assert!(items[&(2, 1, 0)].cover.is_some());
        assert_eq!(
            download_filename(None, "Playlist", "mp4", Some((1, Some(2)))).unwrap(),
            "Playlist-000001-000002.mp4"
        );
    }

    #[test]
    fn playlist_summary_counts_only_requested_items() {
        assert_eq!(
            playlist_selection_count(Some(8), Some("1-4,2,7-10")),
            Some(6)
        );
        assert_eq!(
            playlist_selection_count(Some(8), Some("1-4294967295")),
            Some(8)
        );
        assert_eq!(playlist_selection_count(Some(8), Some("7-3,1")), Some(1));
        assert_eq!(playlist_completion_notice(6, Some(6), false, 0), None);
        assert_eq!(
            playlist_completion_notice(6, Some(6), false, 2).as_deref(),
            Some("Requested subtitles were unavailable for 2 downloaded videos.")
        );
    }

    #[test]
    fn parses_ytdlp_progress_with_optional_fields() {
        assert_eq!(
            parse_ytdlp_progress_line(" SLIPSTREAM|2048|NA|4096|1024.7|2\r\n"),
            Some(DownloadProgress {
                downloaded_bytes: 2048,
                total_bytes: Some(4096),
                speed_bps: Some(1024),
                eta_seconds: Some(2)
            })
        );
        assert_eq!(
            parse_ytdlp_progress_line("SLIPSTREAM|4|5|7|NA|NA")
                .unwrap()
                .total_bytes,
            Some(5)
        );
        for line in [
            "other|1|2|3|4|5",
            "SLIPSTREAM|NA|2|3|4|5",
            "SLIPSTREAM|1|2|3|4",
            "SLIPSTREAM|1|2|3|4|5|6",
        ] {
            assert!(parse_ytdlp_progress_line(line).is_none());
        }
    }

    #[test]
    fn reads_playlist_progress_and_keeps_legacy_progress_api() {
        let line = "SLIPSTREAM|2048|NA|4096|1024.7|2|8|6|140";
        let progress = parse_ytdlp_progress_line(line).unwrap();
        assert_eq!(progress.downloaded_bytes, 2048);
        assert_eq!(progress.total_bytes, Some(4096));
        assert_eq!(
            parse_ytdlp_progress_event(line),
            Some(MediaProgressEvent::PlaylistDownloading {
                progress,
                playlist_index: 8,
                playlist_count: Some(6),
                format_id: Some("140".into()),
            })
        );
        assert!(matches!(
            parse_ytdlp_progress_event("SLIPSTREAM|4|5|NA|NA|NA|3|NA"),
            Some(MediaProgressEvent::PlaylistDownloading {
                playlist_index: 3,
                playlist_count: None,
                ..
            })
        ));
        assert!(matches!(
            parse_ytdlp_progress_event("SLIPSTREAM|4|5|NA|NA|NA|NA|NA|18"),
            Some(MediaProgressEvent::Downloading(_))
        ));
    }

    #[test]
    fn parses_ffmpeg_progress_blocks() {
        let mut parser = FfmpegProgressParser::default();
        for line in [
            "total_size=200",
            "out_time_us=350000",
            "speed=1.5x",
            "ignored=1",
        ] {
            assert!(parser.push_line(line).is_none());
        }
        assert_eq!(
            parser.push_line("progress=continue"),
            Some(FfmpegProgress {
                out_time_micros: Some(350_000),
                total_bytes: Some(200),
                speed: Some(1.5),
                finished: false,
                combined_percent: None,
            })
        );
        parser.push_line("out_time_us=-23000");
        parser.push_line("speed=N/A");
        assert_eq!(
            parser.push_line("progress=end"),
            Some(FfmpegProgress {
                finished: true,
                ..FfmpegProgress::default()
            })
        );
    }

    #[test]
    fn uses_safe_unicode_titles_and_preserves_playlist_suffixes() {
        for title in ["東京建築_4K_HDR", "ملف_تجريبي", "Café & Crème [4K 60fps]"] {
            assert_eq!(
                download_filename(None, title, "mp4", None).unwrap(),
                format!("{title}.mp4")
            );
            assert_eq!(
                download_filename(None, title, "mp4", Some((5, None))).unwrap(),
                format!("{title}-000005.mp4")
            );
        }
        let name = download_filename(None, &"東".repeat(100), "mkv", Some((20, None))).unwrap();
        assert!(name.ends_with("-000020.mkv"));
        assert!(name.len() <= 200);
        validate_filename(&name).unwrap();
        assert_eq!(
            download_filename(Some("My Video.v2"), "ignored", "mp4", None).unwrap(),
            "My Video.v2.mp4"
        );
        assert_eq!(
            download_filename(Some("clip.mp4"), "ignored", "mp3", None).unwrap(),
            "clip.mp3"
        );
        assert_eq!(
            download_filename(Some("clip.MP3"), "ignored", "mp3", None).unwrap(),
            "clip.MP3"
        );
        assert_eq!(container_language("EN", MediaContainer::Mp4), "eng");
        assert_eq!(container_language("EN-US", MediaContainer::Mkv), "eng");
        assert_eq!(container_language("en-US", MediaContainer::Webm), "en-US");
    }

    #[test]
    fn computes_progress_percentages() {
        let dl = DownloadProgress {
            downloaded_bytes: 500,
            total_bytes: Some(1000),
            speed_bps: Some(100),
            eta_seconds: Some(5),
        };
        assert_eq!(dl.percent(), Some(50.0));
        assert_eq!(
            DownloadProgress {
                downloaded_bytes: 1500,
                total_bytes: Some(1000),
                ..DownloadProgress::default()
            }
            .percent(),
            Some(99.0)
        );
        assert_eq!(DownloadProgress::default().percent(), None);

        assert_eq!(
            FfmpegProgress {
                out_time_micros: Some(500_000),
                ..FfmpegProgress::default()
            }
            .percent(1_000_000),
            Some(50.0)
        );
        assert_eq!(
            FfmpegProgress {
                finished: true,
                ..FfmpegProgress::default()
            }
            .percent(0),
            Some(99.0)
        );
    }

    #[test]
    fn rejects_overlong_download_filename_and_unexpected_playlist() {
        let too_long = "a".repeat(200);
        assert!(matches!(
            prevalidate_download_filename(Some(&too_long), None, None, false),
            Err(MediaError::Path(
                slipstream_protocol::PathSecurityError::TooLong
            ))
        ));
        let exact = "a".repeat(196);
        assert_eq!(
            prevalidate_download_filename(Some(&exact), None, Some(MediaContainer::Mp4), false)
                .unwrap()
                .as_deref(),
            Some(exact.as_str())
        );

        let playlist_probe = MediaProbeResult {
            has_direct_http_formats: false,
            title: "Playlist".into(),
            source_url: "https://example.com/playlist?list=PL1".into(),
            extractor: "youtube:tab".into(),
            duration_seconds: None,
            thumbnail_url: None,
            is_playlist: true,
            playlist_count: Some(2),
            playlist_entries: Vec::new(),
            playlist_items: Vec::new(),
            formats: Vec::new(),
            subtitles: Vec::new(),
            audio_tracks: Vec::new(),
            runtime_diagnostic: None,
        };
        assert!(matches!(
            validate_probe_matches_mode(false, &playlist_probe, &playlist_probe.source_url),
            Err(MediaError::InvalidArgument {
                kind: "playlist URL requires playlist mode",
                ..
            })
        ));
        assert!(
            validate_probe_matches_mode(true, &playlist_probe, &playlist_probe.source_url).is_ok()
        );
    }

    #[test]
    fn single_video_stream_progress_and_format_unavailable_classifier() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        let video_line = "SLIPSTREAM|500|1000|NA|100|5|1|1|137";
        let audio_line = "SLIPSTREAM|100|200|NA|50|2|1|1|140";
        assert_eq!(
            parse_ytdlp_progress_event(video_line),
            Some(MediaProgressEvent::PlaylistDownloading {
                progress: DownloadProgress {
                    downloaded_bytes: 500,
                    total_bytes: Some(1000),
                    speed_bps: Some(100),
                    eta_seconds: Some(5),
                },
                playlist_index: 1,
                playlist_count: Some(1),
                format_id: Some("137".into()),
            })
        );
        assert_eq!(
            parse_ytdlp_progress_line(audio_line),
            Some(DownloadProgress {
                downloaded_bytes: 100,
                total_bytes: Some(200),
                speed_bps: Some(50),
                eta_seconds: Some(2),
            })
        );

        for (stderr, expected) in [
            (
                "ERROR: [youtube] dQw4w9WgXcQ: Requested format is not available. Use --list-formats",
                true,
            ),
            ("ERROR: Requested format not available", true),
            ("ERROR: HTTP Error 403: Forbidden", false),
            ("ERROR: HTTP Error 404: Not Found", false),
        ] {
            let err = MediaError::ToolFailed {
                tool: "yt-dlp",
                stderr: stderr.into(),
                status: std::process::ExitStatus::from_raw(1),
            };
            assert_eq!(is_format_unavailable_error(&err), expected, "{stderr}");
        }
    }
}
