use std::{
    fmt::Write,
    sync::atomic::{AtomicU64, Ordering},
};

use serde_json::Value;

use super::*;
use crate::{
    args::validate_clip,
    jsruntime::JsRuntime,
    probe::{probe_builder, run_probe},
    stream_downloader::{direct_streams, StreamDownloader, StreamSource},
};

#[cfg(test)]
mod tests;

pub(super) struct DirectJob<'a> {
    pub request: &'a AddMediaDownloadRequest,
    pub options: &'a DownloadOptions,
    pub probe: &'a MediaProbeResult,
    pub probe_options: &'a ProbeOptions,
    pub binary: &'a ResolvedBinary,
    pub runtime: Option<&'a JsRuntime>,
    pub extract_timeout: Duration,
    pub stage: &'a Stage,
    pub preset: Option<AudioPreset>,
    pub clip: Option<(f64, f64)>,
    pub cover_art: bool,
    pub filename: Option<&'a str>,
    pub progress: Option<&'a Sender<MediaProgressEvent>>,
}

impl DirectJob<'_> {
    pub(super) async fn run(
        &self,
        pipeline: &MediaPipeline,
    ) -> Result<Option<DownloadOutcome>, MediaError> {
        let Ok(downloader) = StreamDownloader::new(self.options.stream_control.as_ref()) else {
            return Ok(None);
        };
        self.run_with_downloader(pipeline, &downloader).await
    }

    async fn run_with_downloader(
        &self,
        pipeline: &MediaPipeline,
        downloader: &StreamDownloader,
    ) -> Result<Option<DownloadOutcome>, MediaError> {
        emit(
            self.progress,
            MediaProgressEvent::Phase(MediaPhase::Connecting),
        )
        .await;
        let selection = select_format(
            probe_builder(&self.request.url, self.probe_options, self.runtime)?,
            self.request,
            false,
            self.preset,
        )?;
        let Ok(info) = self.extract(selection).await else {
            return Ok(None);
        };
        let Some(sources) = direct_streams(&info, &self.request.url) else {
            return Ok(None);
        };
        let scratch = Stage::create(&self.stage.path).await?;
        let resume = self
            .options
            .stream_resume_dir
            .as_deref()
            .unwrap_or(&scratch.path);
        let has_saved_data = if resume != scratch.path {
            let root = resume.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::stream_downloader::has_valid_checkpoint(&root)
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        let mut inputs = Vec::new();
        let mut transferred = 0u64;
        for (index, source) in sources.iter().enumerate() {
            let path = self
                .stage
                .path
                .join(format!("stream-{index}.{}", source.extension));
            let checkpoint = resume.join(format!("stream-{index}"));
            let observed = AtomicU64::new(0);
            let report = |mut sample: DownloadProgress| {
                let previous = observed.fetch_max(sample.downloaded_bytes, Ordering::Relaxed);
                if sample.downloaded_bytes < previous {
                    return;
                }
                sample.downloaded_bytes = transferred.saturating_add(sample.downloaded_bytes);
                sample.total_bytes = if index + 1 == sources.len() {
                    sample
                        .total_bytes
                        .and_then(|bytes| transferred.checked_add(bytes))
                } else {
                    sample.eta_seconds = None;
                    None
                };
                if let Some(progress) = self.progress {
                    let _ = progress.try_send(MediaProgressEvent::DirectDownloading(sample));
                }
            };
            let sequential_head = self.options.sequential_head_priority
                && sources.len() == 1
                && self.preset.is_none();
            let result = downloader
                .download_with_priority(
                    source.clone(),
                    &checkpoint,
                    &path,
                    sequential_head,
                    |id| async move {
                        emit(
                            self.progress,
                            MediaProgressEvent::Phase(MediaPhase::RefreshingLink),
                        )
                        .await;
                        self.refresh(&id).await
                    },
                    report,
                )
                .await;
            match result {
                Ok(bytes) => transferred = transferred.saturating_add(bytes),
                Err(error) if has_saved_data => return Err(error),
                Err(_) if transferred == 0 && observed.load(Ordering::Relaxed) == 0 => {
                    return Ok(None)
                }
                Err(error) => return Err(error),
            }
            inputs.push(path);
        }
        emit(
            self.progress,
            MediaProgressEvent::DirectDownloading(DownloadProgress {
                downloaded_bytes: transferred,
                total_bytes: Some(transferred),
                ..Default::default()
            }),
        )
        .await;

        let cover = self.cover_art || self.options.embed_thumbnail || self.request.embed_thumbnail;
        let mut local = self.sidecars(pipeline, cover).await?;
        let cover_after_clip = if self.clip.is_some() {
            local.cover_art.take()
        } else {
            None
        };
        let target = self.request.target_container.or_else(|| {
            (cover && self.preset.is_none() && sources.iter().all(|s| s.extension != "mp4"))
                .then_some(MediaContainer::Mkv)
        });
        let embed_chapters = self.options.embed_chapters || self.request.embed_chapters;
        let chapters = if embed_chapters {
            self.write_chapters(&info).await?
        } else {
            None
        };
        if self.options.embed_metadata {
            local
                .metadata
                .title
                .get_or_insert_with(|| self.probe.title.clone());
            if local.metadata.artist.is_none() {
                local.metadata.artist = info["uploader"].as_str().map(str::to_owned);
            }
        }
        let native = if inputs.len() == 1 {
            inputs.remove(0)
        } else {
            let preferred = if self.preset.is_some() {
                MediaContainer::Mkv
            } else {
                target.unwrap_or_else(|| default_container(&inputs[0]))
            };
            let output = self
                .stage
                .path
                .join(format!("joined.{}", container_extension(preferred)));
            let result = self
                .join(pipeline, &inputs, &sources, preferred, &output)
                .await;
            if matches!(result, Err(MediaError::ToolFailed { .. }))
                && target.is_none()
                && preferred != MediaContainer::Mkv
            {
                let fallback = output.with_extension("mkv");
                self.join(pipeline, &inputs, &sources, MediaContainer::Mkv, &fallback)
                    .await?;
                fallback
            } else {
                result?;
                output
            }
        };
        let native_container = default_container(&native);
        let conversion = match self.preset {
            Some(AudioPreset::Original) => {
                let source = sources
                    .iter()
                    .find(|source| source.has_audio)
                    .ok_or(MediaError::NoMedia)?;
                Some(Conversion::OriginalAudio(original_audio_target(
                    source, cover,
                )))
            }
            Some(preset) => Some(Conversion::Audio(preset)),
            None if local.requires_conversion()
                || target.is_some_and(|target| target != native_container)
                || self.request.lossless_remux && inputs.is_empty() =>
            {
                Some(Conversion::Remux(target.unwrap_or(native_container)))
            }
            None => None,
        };
        let converted = if let Some(conversion) = conversion {
            let output = self.stage.path.join(format!(
                "converted.{}",
                container_extension(conversion.container())
            ));
            pipeline
                .convert(&native, &output, conversion, &local, self.progress)
                .await?;
            output
        } else {
            native
        };
        let container =
            conversion.map_or_else(|| default_container(&converted), Conversion::container);
        let mut staged = if self.clip.is_some() || chapters.is_some() {
            self.finish(pipeline, &converted, container, chapters.as_deref())
                .await?
        } else {
            converted
        };
        if let Some(cover_art) = cover_after_clip {
            let output = self
                .stage
                .path
                .join(format!("covered.{}", container_extension(container)));
            let conversion = if self.preset.is_some() {
                Conversion::OriginalAudio(container)
            } else {
                Conversion::Remux(container)
            };
            // The cover is a picture at timestamp zero, so attach it after seeking.
            pipeline
                .convert(
                    &staged,
                    &output,
                    conversion,
                    &LocalMediaOptions {
                        cover_art: Some(cover_art),
                        ..Default::default()
                    },
                    self.progress,
                )
                .await?;
            staged = output;
        }
        let title = format_media_filename(
            &self.options.filename_template,
            &self.probe.title,
            info["uploader"].as_str(),
            info["upload_date"].as_str(),
            info["id"].as_str(),
            None,
        );
        let name = download_filename(self.filename, &title, &extension(&staged), None)?;
        let destination = destination(&self.stage.root, &name).await?;
        emit(
            self.progress,
            MediaProgressEvent::Phase(MediaPhase::Verifying),
        )
        .await;
        pipeline.verify_staged_media(&staged).await?;
        let paths = self
            .stage
            .publish(
                &[(staged, destination)],
                (!self.options.skip_download_mark).then_some(self.request.url.as_str()),
            )
            .await?;
        Ok(Some(DownloadOutcome {
            paths,
            completion_notice: None,
        }))
    }

    async fn extract(&self, selection: BuildYtDlpArgs) -> Result<Value, MediaError> {
        let bytes = run_probe(
            self.binary,
            selection,
            &self.request.url,
            self.extract_timeout,
        )
        .await?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn refresh(&self, format_id: &str) -> Result<StreamSource, MediaError> {
        let selection = probe_builder(&self.request.url, self.probe_options, self.runtime)?
            .format(format_id)?;
        let info = self.extract(selection).await?;
        direct_streams(&info, &self.request.url)
            .into_iter()
            .flatten()
            .find(|source| source.format_id == format_id)
            .ok_or(MediaError::ExpiredStream)
    }

    async fn sidecars(
        &self,
        pipeline: &MediaPipeline,
        cover: bool,
    ) -> Result<LocalMediaOptions, MediaError> {
        let mut local = LocalMediaOptions {
            normalize_audio: self.request.normalize_audio,
            metadata: self.options.metadata.clone(),
            ..Default::default()
        };
        let langs = &self.request.embed_subtitles_langs;
        if langs.is_empty() && !cover {
            return Ok(local);
        }
        let mut args = crate::probe::apply_probe_options(
            BuildYtDlpArgs::download(false),
            &self.request.url,
            self.probe_options,
            self.runtime,
        )?
        .skip_download()
        .ffmpeg_location(&pipeline.tools.ffmpeg().path)?
        .subtitles(langs)?;
        if cover {
            args = args.write_thumbnail().convert_thumbnail_to_png();
        }
        run_streaming(
            self.binary,
            "yt-dlp",
            &args.build(&self.request.url)?,
            Some(&self.stage.path),
            None,
        )
        .await?;
        // yt-dlp writes sidecars by template, independently of the selected media format.
        for language in langs {
            let mut found = None;
            for ext in ["srt", "vtt"] {
                let path = self
                    .stage
                    .path
                    .join(format!("media-000001.{language}.{ext}"));
                if fs::try_exists(&path).await.unwrap_or(false) {
                    found = Some(path);
                    break;
                }
            }
            local.subtitles.push(SubtitleInput {
                path: found
                    .ok_or_else(|| MediaError::argument("missing downloaded subtitle", language))?,
                language: language.clone(),
            });
        }
        if cover {
            let path = self.stage.path.join("media-000001.png");
            if !fs::try_exists(&path).await.unwrap_or(false) {
                return Err(MediaError::InvalidToolOutput {
                    tool: "yt-dlp",
                    kind: "downloaded cover art",
                });
            }
            local.cover_art = Some(path);
        }
        Ok(local)
    }

    async fn join(
        &self,
        pipeline: &MediaPipeline,
        inputs: &[PathBuf],
        sources: &[StreamSource],
        container: MediaContainer,
        output: &Path,
    ) -> Result<(), MediaError> {
        let mut args = BuildFfmpegArgs::new();
        for input in inputs {
            args.input(&canonical_input(input).await?)?;
        }
        for (index, source) in sources.iter().enumerate() {
            if source.has_video {
                args.option("-map", format!("{index}:V:0"));
            }
            if source.has_audio {
                args.option("-map", format!("{index}:a:0"));
            }
        }
        args.option("-c", "copy");
        self.ffmpeg(pipeline, args, output, container).await
    }

    async fn finish(
        &self,
        pipeline: &MediaPipeline,
        input: &Path,
        container: MediaContainer,
        chapters: Option<&Path>,
    ) -> Result<PathBuf, MediaError> {
        let mut args = BuildFfmpegArgs::new();
        args.input(&canonical_input(input).await?)?;
        if let Some(chapters) = chapters {
            args.chapter_input(chapters)?;
            args.option("-map_chapters", "1");
            args.option("-map_metadata", "0");
        }
        args.option("-map", "0");
        args.option("-c", "copy");
        if let Some((start, end)) = self.clip {
            validate_clip(start, end)?;
            args.option("-ss", format!("{start:.6}"));
            args.option("-t", format!("{:.6}", end - start));
            // Re-encode picture streams so the clip can start between keyframes.
            // Capital V excludes attached cover images.
            args.option(
                "-c:V",
                if container == MediaContainer::Webm {
                    "libvpx-vp9"
                } else {
                    "libx264"
                },
            );
        }
        let output = self
            .stage
            .path
            .join(format!("finished.{}", container_extension(container)));
        self.ffmpeg(pipeline, args, &output, container).await?;
        Ok(output)
    }

    async fn ffmpeg(
        &self,
        pipeline: &MediaPipeline,
        args: BuildFfmpegArgs,
        output: &Path,
        container: MediaContainer,
    ) -> Result<(), MediaError> {
        emit(
            self.progress,
            MediaProgressEvent::Remuxing(FfmpegProgress::default()),
        )
        .await;
        pipeline
            .run_ffmpeg_with_self_repair(
                &args.build(output, container)?,
                Some(&self.stage.path),
                self.progress,
            )
            .await
    }

    async fn write_chapters(&self, info: &Value) -> Result<Option<PathBuf>, MediaError> {
        let Some(chapters) = info["chapters"].as_array() else {
            return Ok(None);
        };
        let text = chapter_metadata(chapters, self.clip);
        if text == ";FFMETADATA1\n" {
            return Ok(None);
        }
        let path = self.stage.path.join("chapters.ffmeta");
        fs::write(&path, text)
            .await
            .map_err(|error| MediaError::io("write media chapters", &path, error))?;
        Ok(Some(path))
    }
}

fn original_audio_target(source: &StreamSource, cover: bool) -> MediaContainer {
    match source
        .audio_codec
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "opus" if !cover => MediaContainer::Opus,
        "mp3" => MediaContainer::Mp3,
        "flac" => MediaContainer::Flac,
        "aac" => MediaContainer::M4a,
        codec if codec.starts_with("mp4a.") => MediaContainer::M4a,
        _ if cover => MediaContainer::Mkv,
        _ => original_audio_container(Path::new(&format!("audio.{}", source.extension))),
    }
}

fn chapter_metadata(chapters: &[Value], clip: Option<(f64, f64)>) -> String {
    let mut text = String::from(";FFMETADATA1\n");
    let (offset, end) = clip.unwrap_or((0.0, f64::INFINITY));
    for chapter in chapters.iter().take(1_000) {
        let (Some(start), Some(stop)) =
            (chapter["start_time"].as_f64(), chapter["end_time"].as_f64())
        else {
            continue;
        };
        // FFmpeg rebases the chapter input by the output seek time.
        let start = (start.max(offset) * 1_000.0).round() as u64;
        let stop = (stop.min(end) * 1_000.0).round() as u64;
        if start >= stop {
            continue;
        }
        let _ = write!(
            text,
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={start}\nEND={stop}\ntitle="
        );
        for character in chapter["title"]
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(512)
        {
            match character {
                '\n' | '\r' => text.push(' '),
                '\\' | '=' | ';' | '#' => {
                    text.push('\\');
                    text.push(character);
                }
                character if !character.is_control() => text.push(character),
                _ => {}
            }
        }
        text.push('\n');
    }
    text
}
