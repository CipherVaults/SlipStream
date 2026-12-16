//! gallery-dl integration with fixed arguments and confined image outputs.

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use slipstream_protocol::{
    safe_join_under, sanitize_title_to_filename, validate_http_proxy_url, validate_http_url,
    AppSettings,
};
use tokio::{fs, sync::mpsc::Sender};
use uuid::Uuid;

use crate::{
    args::{extension, sidecar_path},
    autoupdate::{retry_stale, HelperKind, HelperStore},
    motw::{is_regular_file, write_mark_of_the_web},
    toolchain::{capture, command, discover_gallery_dl, read_stderr, spawn_sidecar},
    DownloadOptions, DownloadProgress, MediaError, MediaProgressEvent, ResolvedBinary,
};

const TOOL: &str = "gallery-dl";
const MAX_IMAGES: usize = 10_000;
const MAX_OUTPUT: usize = 16 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryItem {
    pub url: String,
    pub filename: Option<String>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GalleryProbe {
    pub title: String,
    pub extractor: Option<String>,
    pub items: Vec<GalleryItem>,
}

#[derive(Debug, Clone, Copy)]
pub enum GalleryAction<'a> {
    DumpJson,
    GetUrls,
    Download(&'a Path),
}

pub fn build_gallery_args(
    url: &str,
    action: GalleryAction<'_>,
    proxy: Option<&str>,
) -> Result<Vec<OsString>, MediaError> {
    let url = validate_http_url(url)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(MediaError::argument("gallery URL", "embedded credentials"));
    }
    slipstream_engine::validate_redirect_target(&url, url.as_str(), false)
        .map_err(|_| MediaError::argument("gallery URL", "unsafe destination"))?;
    let mut args: Vec<OsString> = [
        "--config-ignore",
        "--no-input",
        "--no-colors",
        "--no-postprocessors",
        "--windows-filenames",
        "-o",
        "downloader.ytdl.enabled=false",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    match action {
        GalleryAction::DumpJson => args.push("--dump-json".into()),
        GalleryAction::GetUrls => args.push("--resolve-urls".into()),
        GalleryAction::Download(path) => {
            args.push("--directory".into());
            args.push(sidecar_path(path)?.into());
        }
    }
    if let Some(proxy) = proxy {
        args.push("--proxy".into());
        args.push(validate_http_proxy_url(proxy)?.as_str().into());
    }
    args.extend([OsString::from("--"), url.as_str().into()]);
    Ok(args)
}

pub fn parse_gallery_json(bytes: &[u8]) -> Result<GalleryProbe, MediaError> {
    let value: Value = serde_json::from_slice(bytes).map_err(|_| bad_output("JSON"))?;
    let rows = value
        .as_array()
        .ok_or_else(|| bad_output("JSON messages"))?;
    let mut result = GalleryProbe {
        title: String::new(),
        extractor: None,
        items: Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let Some(kind) = row[0].as_i64() else {
            continue;
        };
        let metadata = match kind {
            2 => &row[1], // Directory
            3 => &row[2], // Url
            _ => continue,
        };
        if result.title.is_empty() {
            result.title = ["title", "gallery_title", "album", "name"]
                .iter()
                .find_map(|key| {
                    metadata[*key]
                        .as_str()
                        .map(str::trim)
                        .filter(|text| !text.is_empty())
                })
                .unwrap_or_default()
                .chars()
                .take(180)
                .collect();
        }
        if result.extractor.is_none() {
            result.extractor = metadata["category"]
                .as_str()
                .map(|value| value.chars().take(64).collect());
        }
        if kind == 3 && result.items.len() < MAX_IMAGES {
            if let Some(url) = row[1]
                .as_str()
                .and_then(gallery_url)
                .filter(|url| seen.insert(url.clone()))
            {
                let filename = metadata["filename"]
                    .as_str()
                    .zip(metadata["extension"].as_str())
                    .filter(|(_, ext)| is_image(ext))
                    .and_then(|(name, ext)| sanitize_title_to_filename(name, ext).ok());
                result.items.push(GalleryItem { url, filename });
            }
        }
    }
    if result.title.is_empty() {
        result.title = "Gallery".into();
    }
    Ok(result)
}

fn gallery_url(raw: &str) -> Option<String> {
    if raw.len() > 4096 {
        return None;
    }
    let url = validate_http_url(raw).ok()?;
    slipstream_engine::validate_redirect_target(&url, url.as_str(), false).ok()?;
    (url.username().is_empty() && url.password().is_none()).then(|| url.to_string())
}

fn is_image(ext: &str) -> bool {
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "jpe"
            | "png"
            | "gif"
            | "webp"
            | "avif"
            | "bmp"
            | "tif"
            | "tiff"
            | "jxl"
            | "heic"
            | "heif"
    )
}

fn bad_output(kind: &'static str) -> MediaError {
    MediaError::InvalidToolOutput { tool: TOOL, kind }
}

pub async fn probe_gallery(
    binary: &ResolvedBinary,
    url: &str,
    proxy: Option<&str>,
) -> Result<GalleryProbe, MediaError> {
    let output = run_probe(binary, url, GalleryAction::DumpJson, proxy).await?;
    let mut result = parse_gallery_json(&output)?;
    if result.items.is_empty() {
        // Resolving an intermediary gallery can require walking its queued URLs.
        let output = run_probe(binary, url, GalleryAction::GetUrls, proxy).await?;
        let mut seen = std::collections::HashSet::new();
        result.items = String::from_utf8_lossy(&output)
            .lines()
            .filter_map(gallery_url)
            .filter(|url| seen.insert(url.clone()))
            .take(MAX_IMAGES)
            .map(|url| GalleryItem {
                url,
                filename: None,
            })
            .collect();
    }
    if result.items.is_empty() {
        return Err(MediaError::NoMedia);
    }
    Ok(result)
}

async fn run_probe(
    binary: &ResolvedBinary,
    url: &str,
    action: GalleryAction<'_>,
    proxy: Option<&str>,
) -> Result<Vec<u8>, MediaError> {
    let mut cmd = command(&binary.path, TOOL);
    cmd.args(build_gallery_args(url, action, proxy)?);
    capture(cmd, &binary.path, TOOL, Duration::from_secs(90), MAX_OUTPUT).await
}

pub(crate) async fn download(
    url: &str,
    root: &Path,
    options: &DownloadOptions,
    custom: Option<&Path>,
    store: Option<&HelperStore>,
    auto_update: bool,
    progress: Option<&Sender<MediaProgressEvent>>,
) -> Result<Vec<PathBuf>, MediaError> {
    let lease = if let (None, Some(store)) = (custom, store) {
        store.acquire(HelperKind::GalleryDl).await?
    } else {
        None
    };
    let (binary, lease) = if let Some(lease) = lease {
        (lease.resolved(), Some(lease))
    } else {
        match discover_gallery_dl(custom, None).await {
            Ok(binary) => (binary, None),
            Err(MediaError::BinaryNotFound { .. })
                if auto_update && custom.is_none() && store.is_some() =>
            {
                let lease = store
                    .expect("managed gallery store")
                    .ensure(HelperKind::GalleryDl, true)
                    .await?
                    .ok_or(MediaError::MissingTool { tool: TOOL })?;
                (lease.resolved(), Some(lease))
            }
            Err(error) => return Err(error),
        }
    };
    let version = binary.version.clone();
    retry_stale(
        (binary, lease),
        |(binary, lease)| async move {
            let _lease = lease;
            download_once(&binary, url, root, options, progress).await
        },
        async {
            let Some(store) = store.filter(|_| auto_update && custom.is_none()) else {
                return Ok(None);
            };
            Ok(store
                .ensure_newer_than(HelperKind::GalleryDl, true, Some(&version))
                .await?
                .filter(|lease| {
                    lease.version().trim_start_matches('v') != version.trim_start_matches('v')
                })
                .map(|lease| (lease.resolved(), Some(lease))))
        },
    )
    .await
    .map_err(|error| crate::args::protect_ytdlp_error(error, options.proxy.as_deref(), None, None))
}

/// Download a gallery without discovering unrelated video helpers.
pub async fn download_gallery(
    url: &str,
    root: &Path,
    options: &DownloadOptions,
    settings: &AppSettings,
    store: Option<&HelperStore>,
    progress: Option<&Sender<MediaProgressEvent>>,
) -> Result<Vec<PathBuf>, MediaError> {
    let root = crate::pipeline::canonical_save_dir(root, false).await?;
    download(
        url,
        &root,
        options,
        settings
            .media_power
            .gallery_dl_path
            .as_deref()
            .map(Path::new),
        store,
        settings.media_power.auto_update_helpers,
        progress,
    )
    .await
}

async fn download_once(
    binary: &ResolvedBinary,
    url: &str,
    root: &Path,
    options: &DownloadOptions,
    progress: Option<&Sender<MediaProgressEvent>>,
) -> Result<Vec<PathBuf>, MediaError> {
    let proxy = options.proxy.as_deref();
    crate::pipeline::emit(progress, MediaProgressEvent::Probing).await;
    let probe = probe_gallery(binary, url, proxy).await?;
    let title = probe.title;
    let count = probe.items.len() as u32;
    let url_parsed = validate_http_url(url)?;
    let host = url_parsed.host_str().unwrap_or("gallery");
    let folder = sanitize_title_to_filename(&format!("{host} - {title}"), "tmp")?;
    let folder = folder.trim_end_matches(".tmp");
    crate::pipeline::emit(
        progress,
        MediaProgressEvent::Probed {
            title,
            is_playlist: false,
            playlist_count: Some(count),
        },
    )
    .await;

    crate::pipeline::emit(
        progress,
        MediaProgressEvent::Phase(slipstream_protocol::MediaPhase::Connecting),
    )
    .await;
    let path = safe_join_under(root, &format!(".slipstream-gallery-{}", Uuid::new_v4()))?;
    std::fs::create_dir(&path)
        .map_err(|error| MediaError::io("create gallery stage", &path, error))?;
    let stage = GalleryStage(path);
    let mut cmd = command(&binary.path, TOOL);
    cmd.args(build_gallery_args(
        url,
        GalleryAction::Download(&stage.0),
        proxy,
    )?)
    .current_dir(&stage.0);
    let mut process = spawn_sidecar(&mut cmd)
        .map_err(|error| MediaError::io("run gallery-dl", &binary.path, error))?;
    let mut stdout = process
        .child
        .stdout
        .take()
        .expect("gallery stdout is piped");
    let stderr = process
        .child
        .stderr
        .take()
        .expect("gallery stderr is piped");
    let run = async {
        let mut sink = tokio::io::sink();
        tokio::try_join!(
            tokio::io::copy(&mut stdout, &mut sink),
            read_stderr(stderr),
            process.wait()
        )
    };
    tokio::pin!(run);
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    let mut latest = 0;
    let start = std::time::Instant::now();
    let idle = Duration::from_secs(90);
    let deadline = tokio::time::sleep(Duration::from_secs(45));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            result = &mut run => {
                let (_, stderr, status) = result.map_err(|error| MediaError::io("download gallery", &binary.path, error))?;
                if !status.success() { return Err(MediaError::tool_failed(TOOL, status, stderr)); }
                break;
            }
            _ = &mut deadline => return Err(MediaError::Timeout {
                tool: TOOL,
                timeout: if latest == 0 { Duration::from_secs(45) } else { idle },
            }),
            _ = interval.tick() => {
                let images = image_files(&stage.0).await?;
                let bytes = images.iter().map(|(_, size)| *size).sum::<u64>();
                if bytes <= latest { continue; }
                latest = bytes;
                deadline.as_mut().reset(tokio::time::Instant::now() + idle);
                if let Some(progress) = progress {
                    let _ = progress.try_send(MediaProgressEvent::Downloading(DownloadProgress {
                        downloaded_bytes: bytes, speed_bps: Some((bytes as f64 / start.elapsed().as_secs_f64().max(0.01)) as u64),
                        ..DownloadProgress::default()
                    }));
                }
            }
        }
    }
    crate::pipeline::emit(
        progress,
        MediaProgressEvent::Phase(slipstream_protocol::MediaPhase::Verifying),
    )
    .await;
    let images = image_files(&stage.0).await?;
    if images.is_empty() {
        return Err(MediaError::NoMedia);
    }
    let destination = if options.gallery_flat {
        root.to_owned()
    } else {
        create_gallery_folder(root, folder)?
    };
    let mut files = Vec::with_capacity(images.len());
    for (path, _) in images {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| bad_output("image filename"))?;
        let dest = safe_join_under(&destination, name)?;
        let result = async {
            if !options.skip_download_mark {
                write_mark_of_the_web(&path, url)?;
            }
            crate::motw::publish_staged_file_async(&path, &dest)
                .await
                .map_err(|error| MediaError::io("publish gallery image", &dest, error))
        }
        .await;
        if let Err(error) = result {
            if files.is_empty() {
                if !options.gallery_flat {
                    let _ = fs::remove_dir(&destination).await;
                }
                return Err(error);
            }
            return Err(MediaError::PartialPublish {
                published: files,
                source: Box::new(error),
            });
        }
        files.push(dest);
    }
    Ok(files)
}

pub fn create_gallery_folder(root: &Path, name: &str) -> Result<PathBuf, MediaError> {
    crate::args::validate_filename(name)?;
    for counter in 0..1000 {
        let name = if counter == 0 {
            name.to_owned()
        } else {
            sanitize_title_to_filename(name, &format!("{counter}.gallery"))?
        };
        let path = safe_join_under(root, &name)?;
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(MediaError::io("create gallery folder", path, error)),
        }
    }
    Err(MediaError::DestinationExists(root.join(name)))
}

async fn image_files(root: &Path) -> Result<Vec<(PathBuf, u64)>, MediaError> {
    let io = |error| MediaError::io("read gallery stage", root, error);
    let mut entries = fs::read_dir(root).await.map_err(io)?;
    let mut result = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(io)? {
        let path = entry.path();
        if !is_image(&extension(&path)) {
            continue;
        }
        let meta = fs::symlink_metadata(&path).await.map_err(io)?;
        if !is_regular_file(&meta) || meta.len() == 0 {
            continue;
        }
        crate::args::validate_filename(&entry.file_name().to_string_lossy())?;
        result.push((path, meta.len()));
        if result.len() > MAX_IMAGES {
            return Err(bad_output("image count"));
        }
    }
    result.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    Ok(result)
}

struct GalleryStage(PathBuf);

impl Drop for GalleryStage {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn verifies_probes_and_publishes_gallery_images_without_video_helpers() {
        use sha2::{Digest, Sha256};

        let tool = crate::test_support::RetryTool::build().await;
        let path = tool.executable();
        fs::write(tool.root.join("runtime-version.txt"), b"1.32.0")
            .await
            .unwrap();
        let checksum = hex::encode(Sha256::digest(fs::read(&path).await.unwrap()));
        assert!(matches!(
            discover_gallery_dl(Some(&path), Some(&"0".repeat(64))).await,
            Err(MediaError::ChecksumMismatch { .. })
        ));
        let binary = discover_gallery_dl(Some(&path), Some(&checksum))
            .await
            .unwrap();
        assert_eq!(binary.version, "1.32.0");
        let url = "https://example.com/gallery-fixture";
        let result = probe_gallery(&binary, url, None).await.unwrap();
        assert_eq!(result.title, "Offline gallery");
        assert_eq!(result.items[0].filename.as_deref(), Some("image.jpg"));
        let settings = AppSettings {
            media_power: slipstream_protocol::MediaPowerSettings {
                gallery_dl_path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        for gallery_flat in [false, true] {
            let root = tool.root.join(if gallery_flat { "flat" } else { "nested" });
            fs::create_dir(&root).await.unwrap();
            let options = DownloadOptions {
                gallery_flat,
                ..Default::default()
            };
            let paths = download_gallery(url, &root, &options, &settings, None, None)
                .await
                .unwrap();
            assert_eq!(paths.len(), 1);
            assert_eq!(fs::read(&paths[0]).await.unwrap(), b"fixture image");
            assert_eq!(paths[0].parent().unwrap().ends_with("flat"), gallery_flat);
        }
    }

    #[test]
    fn builds_confined_arguments_and_parses_gallery_messages() {
        let args = build_gallery_args(
            "https://example.org/album?x=1&y=2",
            GalleryAction::DumpJson,
            None,
        )
        .unwrap();
        assert!(args.iter().any(|arg| arg == "--dump-json"));
        assert!(args.iter().any(|arg| arg == "--config-ignore"));
        assert_eq!(args[args.len() - 2], "--");
        assert!(build_gallery_args("file:///tmp/gallery", GalleryAction::GetUrls, None).is_err());
        assert!(build_gallery_args("http://127.0.0.1", GalleryAction::GetUrls, None).is_err());
        let data = br#"[[2,{"title":"Sample Album","category":"sample"}],
            [3,"https://cdn.example.org/1.png",{"filename":"p01","extension":"png"}],
            [3,"https://cdn.example.org/1.png",{}],[3,"file:///secret",{}],
            [4,"https://example.org/other",{}]]"#;
        let probe = parse_gallery_json(data).unwrap();
        assert_eq!(probe.title, "Sample Album");
        assert_eq!(probe.extractor.as_deref(), Some("sample"));
        assert_eq!(probe.items.len(), 1);
        assert_eq!(probe.items[0].filename.as_deref(), Some("p01.png"));
    }
}
