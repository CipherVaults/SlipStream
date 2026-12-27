//! Direct HTTP media downloads. Each range is checkpointed in a private job
//! directory, so dropping the operation leaves only bytes that can be checked
//! and resumed on the next attempt.

use std::{
    future::Future,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use futures_util::{stream, StreamExt, TryStreamExt};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{
        HeaderMap, HeaderName, HeaderValue, ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG,
        IF_RANGE, LAST_MODIFIED, RANGE,
    },
    Client, Response, StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slipstream_protocol::{is_private_or_loopback_ip, validate_http_url};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt},
    sync::{watch, Mutex},
};
use url::Url;

use crate::{
    args::{is_youtube_url, local_demuxer, validate_format_id},
    motw::is_reparse_point,
    DownloadProgress, MediaError,
};

pub const YOUTUBE_RANGE_BYTES: u64 = 10 * 1024 * 1024;
const DEFAULT_RANGE_BYTES: u64 = 8 * 1024 * 1024;
const CONNECTIONS: usize = 4;
const OVERLAP: u64 = 64;
const MAX_RANGES: u64 = 32_768;

#[derive(Debug, Clone)]
pub struct StreamSource {
    pub format_id: String,
    pub extension: String,
    pub has_video: bool,
    pub has_audio: bool,
    pub audio_codec: Option<String>,
    url: Url,
    headers: HeaderMap,
    youtube: bool,
    identity: String,
}

pub(crate) fn direct_http_url(format: &Value) -> Option<&str> {
    if !matches!(format["protocol"].as_str(), Some("http" | "https"))
        || format["has_drm"] == true
        || !format["fragments"].is_null()
        || !format["manifest_url"].is_null()
        || !format["hls_aes"].is_null()
        || format["is_live"] == true
    {
        return None;
    }
    format["url"].as_str()
}

pub(crate) fn direct_streams(info: &Value, source_url: &str) -> Option<Vec<StreamSource>> {
    if ["is_live", "was_live"]
        .iter()
        .any(|name| info[name] == true)
        && (info["is_live"] == true || info["live_status"] == "post_live")
        || matches!(
            info["live_status"].as_str(),
            Some("is_live" | "is_upcoming" | "post_live")
        )
        || info["entries"].is_array()
        || info["has_drm"] == true
    {
        return None;
    }
    let selected = match info["requested_downloads"].as_array().map(Vec::as_slice) {
        Some([download]) => download,
        Some(downloads) if !downloads.is_empty() => return None,
        _ => info,
    };
    let formats = selected["requested_formats"]
        .as_array()
        .or_else(|| info["requested_formats"].as_array())
        .filter(|formats| !formats.is_empty())
        .map_or_else(|| std::slice::from_ref(selected), Vec::as_slice);
    if formats.len() > 2 {
        return None;
    }
    let identity = format!(
        "{}:{}",
        info["extractor_key"].as_str().unwrap_or_default(),
        info["id"]
            .as_str()
            .filter(|id| id.len() <= 256)
            .map_or_else(
                || {
                    let mut url = Url::parse(source_url).ok();
                    if let Some(url) = &mut url {
                        url.set_query(None);
                        url.set_fragment(None);
                    }
                    url.map_or_else(String::new, |url| url.to_string())
                },
                str::to_owned
            )
    );
    let sources: Vec<_> = formats
        .iter()
        .map(|format| {
            let url = validate_http_url(direct_http_url(format)?).ok()?;
            if !url.username().is_empty() || url.password().is_some() {
                return None;
            }
            let format_id = format["format_id"].as_str()?;
            validate_format_id(format_id).ok()?;
            if format_id.contains(['+', '/']) {
                return None;
            }
            let extension = format["ext"].as_str()?.to_ascii_lowercase();
            if !matches!(
                extension.as_str(),
                "mp4"
                    | "m4a"
                    | "webm"
                    | "mkv"
                    | "mp3"
                    | "opus"
                    | "flac"
                    | "aac"
                    | "wav"
                    | "oga"
                    | "ogg"
                    | "mka"
                    | "mov"
                    | "m4v"
            ) {
                return None;
            }
            local_demuxer(&PathBuf::from(format!("stream.{extension}"))).ok()?;
            let has = |name: &str| {
                format[name]
                    .as_str()
                    .is_some_and(|codec| !matches!(codec, "" | "none"))
            };
            let (has_video, has_audio) = (has("vcodec"), has("acodec"));
            if !has_video && !has_audio {
                return None;
            }
            let mut headers = HeaderMap::new();
            for values in [
                &info["http_headers"],
                &selected["http_headers"],
                &format["http_headers"],
            ] {
                for (name, value) in values.as_object().into_iter().flatten() {
                    let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
                    if matches!(
                        name.as_str(),
                        "cookie" | "authorization" | "proxy-authorization"
                    ) {
                        return None;
                    }
                    if matches!(
                        name.as_str(),
                        "accept" | "accept-language" | "user-agent" | "origin" | "referer"
                    ) {
                        headers.insert(name, HeaderValue::from_str(value.as_str()?).ok()?);
                    }
                }
            }
            let youtube = is_youtube_url(source_url)
                || url.host_str().is_some_and(|host| {
                    let host = host.trim_end_matches('.');
                    host == "googlevideo.com" || host.ends_with(".googlevideo.com")
                });
            Some(StreamSource {
                format_id: format_id.into(),
                extension,
                has_video,
                has_audio,
                audio_codec: format["acodec"]
                    .as_str()
                    .filter(|codec| *codec != "none")
                    .map(str::to_owned),
                url,
                headers,
                youtube,
                identity: identity.clone(),
            })
        })
        .collect::<Option<_>>()?;
    if sources.len() == 2
        && (sources.iter().filter(|source| source.has_video).count() != 1
            || sources.iter().filter(|source| source.has_audio).count() != 1)
    {
        return None;
    }
    Some(sources)
}

#[derive(Clone, Debug)]
pub struct MediaTransferControl {
    pub speed_limit: watch::Receiver<Option<u64>>,
}

struct Limiter {
    rate: watch::Receiver<Option<u64>>,
    budget: Mutex<(Option<u64>, f64, Instant)>,
}

impl Limiter {
    fn new(control: Option<&MediaTransferControl>) -> Self {
        let rate = control
            .map(|control| control.speed_limit.clone())
            .unwrap_or_else(|| watch::channel(None).1);
        Self {
            rate,
            budget: Mutex::new((None, 0.0, Instant::now())),
        }
    }

    async fn consume(&self, bytes: usize) {
        let mut rate = self.rate.clone();
        loop {
            let current = rate.borrow_and_update().filter(|rate| *rate > 0);
            let Some(bps) = current else {
                return;
            };
            let delay = {
                let mut budget = self.budget.lock().await;
                let now = Instant::now();
                if budget.0 != current {
                    *budget = (current, 0.0, now);
                }
                let available = budget.1 + now.duration_since(budget.2).as_secs_f64() * bps as f64;
                budget.1 = available.min((64 * 1024).max(bytes) as f64);
                budget.2 = now;
                if budget.1 >= bytes as f64 {
                    budget.1 -= bytes as f64;
                    return;
                }
                Duration::from_secs_f64(((bytes as f64 - budget.1) / bps as f64).min(0.2))
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {},
                Ok(()) = rate.changed() => {},
            }
        }
    }
}

#[derive(Debug)]
struct CheckedDns(bool);

impl Resolve for CheckedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| allowed_ip(address.ip(), allow_loopback))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("blocked media stream destination").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn allowed_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    !is_private_or_loopback_ip(ip) || (allow_loopback && ip.is_loopback())
}

fn stream_error(error: reqwest::Error) -> MediaError {
    MediaError::Stream(error.without_url().to_string())
}

fn failure(message: impl Into<String>) -> MediaError {
    MediaError::Stream(message.into())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Representation {
    total: u64,
    validator: Option<String>,
}

impl Representation {
    fn check(&self, other: &Self) -> Result<(), MediaError> {
        if self.total != other.total
            || self
                .validator
                .as_ref()
                .is_some_and(|old| other.validator.as_ref() != Some(old))
        {
            return Err(failure(
                "the refreshed URL points to a different representation",
            ));
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Checkpoint {
    identity: String,
    format_id: String,
    representation: Representation,
}

// Startup checks directory shape and saved range lengths. The downloader checks
// origin identity, representation, and overlap before it reuses any bytes.
pub fn has_valid_checkpoint(root: &Path) -> bool {
    fn validate(root: &Path) -> Option<bool> {
        let mut has_bytes = false;
        for entry in std::fs::read_dir(root).ok()? {
            let entry = entry.ok()?;
            let name = entry.file_name();
            if !matches!(name.to_str(), Some("stream-0" | "stream-1")) {
                return None;
            }
            let dir = entry.path();
            let meta = std::fs::symlink_metadata(&dir).ok()?;
            if !meta.is_dir() || is_reparse_point(&meta) {
                return None;
            }
            let path = dir.join("representation.json");
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if !meta.is_file() || is_reparse_point(&meta) || meta.len() > 16 * 1024 {
                return None;
            }
            let checkpoint: Checkpoint = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
            if checkpoint.identity.is_empty()
                || validate_format_id(&checkpoint.format_id).is_err()
                || checkpoint.representation.total == 0
            {
                return None;
            }
            for range in std::fs::read_dir(dir).ok()? {
                let range = range.ok()?;
                let name = range.file_name();
                if name == "representation.json" {
                    continue;
                }
                let index: u64 = name.to_str()?.strip_suffix(".range")?.parse().ok()?;
                if index >= MAX_RANGES || name != format!("{index}.range").as_str() {
                    return None;
                }
                let meta = std::fs::symlink_metadata(range.path()).ok()?;
                let fits = [DEFAULT_RANGE_BYTES, YOUTUBE_RANGE_BYTES]
                    .iter()
                    .any(|width| {
                        let remaining = checkpoint
                            .representation
                            .total
                            .saturating_sub(index * width);
                        remaining > 0 && meta.len() <= remaining.min(*width)
                    });
                if !meta.is_file() || is_reparse_point(&meta) || !fits {
                    return None;
                }
                has_bytes |= meta.len() > 0;
            }
        }
        Some(has_bytes)
    }
    validate(root).unwrap_or(false)
}

enum ResponseMode {
    Ranges(Representation),
    Full(Response),
}

pub(crate) struct StreamDownloader {
    client: Client,
    limiter: Limiter,
    allow_loopback: bool,
}

impl StreamDownloader {
    pub(crate) fn new(control: Option<&MediaTransferControl>) -> Result<Self, MediaError> {
        Self::with_loopback(control, false)
    }

    pub(super) fn with_loopback(
        control: Option<&MediaTransferControl>,
        allow_loopback: bool,
    ) -> Result<Self, MediaError> {
        let client = Client::builder()
            .no_proxy()
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .referer(false)
            .dns_resolver(std::sync::Arc::new(CheckedDns(allow_loopback)))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                let previous = attempt.previous().last();
                if attempt.previous().len() >= 8
                    || previous.is_none_or(|previous| {
                        slipstream_engine::validate_redirect_target(
                            previous,
                            attempt.url().as_str(),
                            allow_loopback,
                        )
                        .is_err()
                            || previous.scheme() == "https" && attempt.url().scheme() != "https"
                    })
                {
                    return attempt.error("blocked media stream redirect");
                }
                attempt.follow()
            }))
            .build()
            .map_err(stream_error)?;
        Ok(Self {
            client,
            limiter: Limiter::new(control),
            allow_loopback,
        })
    }

    async fn request(
        &self,
        source: &StreamSource,
        start: u64,
        end: u64,
        validator: Option<&str>,
    ) -> Result<Response, MediaError> {
        slipstream_engine::validate_redirect_target(
            &source.url,
            source.url.as_str(),
            self.allow_loopback,
        )
        .map_err(|_| failure("unsafe media stream destination"))?;
        let mut request = self
            .client
            .get(source.url.clone())
            .headers(source.headers.clone())
            .header(ACCEPT_ENCODING, "identity")
            .header(RANGE, format!("bytes={start}-{}", end - 1));
        if let Some(validator) = validator {
            request = request.header(IF_RANGE, validator);
        }
        let response = request.send().await.map_err(stream_error)?;
        match response.status() {
            StatusCode::FORBIDDEN | StatusCode::GONE => return Err(MediaError::ExpiredStream),
            StatusCode::OK | StatusCode::PARTIAL_CONTENT => {}
            status => return Err(failure(format!("HTTP {status}"))),
        }
        if response
            .headers()
            .get(CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
        {
            return Err(failure("the server encoded a byte range"));
        }
        Ok(response)
    }

    async fn inspect(&self, source: &StreamSource) -> Result<ResponseMode, MediaError> {
        let response = self.request(source, 0, 1, None).await?;
        if response.status() == StatusCode::OK {
            return Ok(ResponseMode::Full(response));
        }
        Ok(ResponseMode::Ranges(representation(&response, 0, 1)?))
    }

    #[cfg(test)]
    pub(crate) async fn download<Refresh>(
        &self,
        source: StreamSource,
        checkpoint_dir: &Path,
        output: &Path,
        refresh: impl FnMut(String) -> Refresh,
        progress: impl Fn(DownloadProgress) + Sync,
    ) -> Result<u64, MediaError>
    where
        Refresh: Future<Output = Result<StreamSource, MediaError>>,
    {
        self.download_with_priority(source, checkpoint_dir, output, false, refresh, progress)
            .await
    }

    pub(crate) async fn download_with_priority<Refresh>(
        &self,
        mut source: StreamSource,
        checkpoint_dir: &Path,
        output: &Path,
        sequential_head: bool,
        mut refresh: impl FnMut(String) -> Refresh,
        progress: impl Fn(DownloadProgress) + Sync,
    ) -> Result<u64, MediaError>
    where
        Refresh: Future<Output = Result<StreamSource, MediaError>>,
    {
        fs::create_dir_all(checkpoint_dir)
            .await
            .map_err(|error| MediaError::io("create stream checkpoint", checkpoint_dir, error))?;
        let metadata = fs::symlink_metadata(checkpoint_dir)
            .await
            .map_err(|error| MediaError::io("inspect stream checkpoint", checkpoint_dir, error))?;
        if is_reparse_point(&metadata) {
            return Err(failure("unsafe stream checkpoint directory"));
        }
        let checkpoint_path = checkpoint_dir.join("representation.json");
        let mut previous = match fs::read(&checkpoint_path).await {
            Ok(bytes) => Some(serde_json::from_slice::<Checkpoint>(&bytes)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(MediaError::io(
                    "read stream checkpoint",
                    &checkpoint_path,
                    error,
                ))
            }
        };
        if previous.as_ref().is_some_and(|checkpoint| {
            checkpoint.identity != source.identity || checkpoint.format_id != source.format_id
        }) {
            return Err(failure(
                "the selected stream changed since the last attempt",
            ));
        }

        let mut refresh_tracker = crate::hls::ProgressBoundedRefresh::new(
            committed_checkpoint_bytes(checkpoint_dir).await,
        );

        loop {
            let mode = self.inspect(&source).await;
            let result = match mode {
                Ok(ResponseMode::Ranges(repr)) => {
                    if let Some(checkpoint) = &previous {
                        checkpoint.representation.check(&repr)?;
                    } else {
                        let checkpoint = Checkpoint {
                            identity: source.identity.clone(),
                            format_id: source.format_id.clone(),
                            representation: repr.clone(),
                        };
                        let bytes = serde_json::to_vec(&checkpoint)?;
                        fs::write(&checkpoint_path, bytes).await.map_err(|error| {
                            MediaError::io("write stream checkpoint", &checkpoint_path, error)
                        })?;
                        previous = Some(checkpoint);
                    }
                    let anchor = &previous.as_ref().expect("range checkpoint").representation;
                    self.ranges(
                        &source,
                        anchor,
                        checkpoint_dir,
                        output,
                        sequential_head,
                        &progress,
                    )
                    .await
                }
                Ok(ResponseMode::Full(response)) if previous.is_none() => {
                    self.full(response, output, &progress).await
                }
                Ok(ResponseMode::Full(_)) => Err(failure(
                    "the refreshed server stopped supporting byte ranges",
                )),
                Err(error) => Err(error),
            };
            match result {
                Err(MediaError::ExpiredStream) => {
                    let current_bytes = committed_checkpoint_bytes(checkpoint_dir).await;
                    if !refresh_tracker.allow_refresh(current_bytes) {
                        return Err(MediaError::ExpiredStream);
                    }
                    let replacement = refresh(source.format_id.clone()).await?;
                    if source.identity != replacement.identity
                        || source.format_id != replacement.format_id
                        || source.extension != replacement.extension
                        || source.youtube != replacement.youtube
                    {
                        return Err(failure(
                            "yt-dlp returned a different stream for the expired format",
                        ));
                    }
                    source = replacement;
                }
                result => return result,
            }
        }
    }

    async fn ranges(
        &self,
        source: &StreamSource,
        repr: &Representation,
        directory: &Path,
        output: &Path,
        sequential_head: bool,
        progress: &(impl Fn(DownloadProgress) + Sync),
    ) -> Result<u64, MediaError> {
        let width = if source.youtube {
            YOUTUBE_RANGE_BYTES
        } else {
            DEFAULT_RANGE_BYTES
        };
        let count = repr.total.div_ceil(width);
        if count > MAX_RANGES {
            return Err(failure("the media stream exceeds the range limit"));
        }
        let mut saved = Vec::with_capacity(count as usize);
        for index in 0..count {
            let path = directory.join(format!("{index}.range"));
            let start = index * width;
            let end = repr.total.min(start + width);
            let committed = match fs::symlink_metadata(&path).await {
                Ok(meta)
                    if meta.is_file() && !is_reparse_point(&meta) && meta.len() <= end - start =>
                {
                    meta.len()
                }
                Ok(_) => return Err(failure("invalid saved media range")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
                Err(error) => {
                    return Err(MediaError::io("inspect saved media range", &path, error))
                }
            };
            saved.push((path, start, end, committed));
        }
        // Compare persisted bytes when there is no origin validator. Each
        // partial or complete range is independently checked before reuse.
        let meter = Meter::new(
            saved.iter().map(|range| range.3).sum(),
            Some(repr.total),
            progress,
        );
        meter.report();
        let start_index = if sequential_head && !saved.is_empty() {
            // Ensure chunk 0 (header bytes) finishes first so preview-while-downloading
            // can safely inspect and open initial playable bytes.
            let (path, start, end, committed) = &saved[0];
            self.range(source, repr, path, *start..*end, *committed, &meter)
                .await?;
            1
        } else {
            0
        };
        stream::iter(start_index..saved.len())
            .map(|index| {
                let (path, start, end, committed) = &saved[index];
                self.range(source, repr, path, *start..*end, *committed, &meter)
            })
            .buffer_unordered(CONNECTIONS)
            .try_collect::<Vec<()>>()
            .await?;
        let mut joined = fs::File::create(output)
            .await
            .map_err(|error| MediaError::io("create stream output", output, error))?;
        for (path, start, end, _) in saved {
            let mut part = fs::File::open(&path)
                .await
                .map_err(|error| MediaError::io("open saved media range", &path, error))?;
            let bytes = tokio::io::copy(&mut part, &mut joined)
                .await
                .map_err(|error| MediaError::io("join media ranges", output, error))?;
            if bytes != end - start {
                return Err(failure("saved media range changed during assembly"));
            }
        }
        joined
            .flush()
            .await
            .map_err(|error| MediaError::io("flush assembled media stream", output, error))?;
        Ok(repr.total)
    }

    async fn range(
        &self,
        source: &StreamSource,
        repr: &Representation,
        path: &Path,
        range: std::ops::Range<u64>,
        committed: u64,
        meter: &Meter<'_, impl Fn(DownloadProgress)>,
    ) -> Result<(), MediaError> {
        let start = range.start + committed;
        if committed > 0 && repr.validator.is_none() {
            let overlap = committed.min(OVERLAP);
            let mut response = self.request(source, start - overlap, start, None).await?;
            repr.check(&representation(&response, start - overlap, start)?)?;
            let mut expected = fs::File::open(path)
                .await
                .map_err(|error| MediaError::io("open media overlap", path, error))?;
            expected
                .seek(io::SeekFrom::End(-(overlap as i64)))
                .await
                .map_err(|error| MediaError::io("seek media overlap", path, error))?;
            let mut bytes = [0; OVERLAP as usize];
            let mut received = Vec::with_capacity(overlap as usize);
            while let Some(bytes) = response.chunk().await.map_err(stream_error)? {
                if received.len() + bytes.len() > overlap as usize {
                    return Err(failure("oversized media overlap"));
                }
                received.extend_from_slice(&bytes);
            }
            expected
                .read_exact(&mut bytes[..overlap as usize])
                .await
                .map_err(|error| MediaError::io("read media overlap", path, error))?;
            if received != bytes[..overlap as usize] {
                return Err(failure("saved bytes differ at the refreshed URL"));
            }
        }
        if start == range.end {
            return Ok(());
        }
        let response = self
            .request(source, start, range.end, repr.validator.as_deref())
            .await?;
        repr.check(&representation(&response, start, range.end)?)?;
        let file = if committed == 0 && !path.exists() {
            fs::File::create_new(path).await
        } else {
            fs::OpenOptions::new().append(true).open(path).await
        }
        .map_err(|error| MediaError::io("open media range", path, error))?;
        self.copy(response, file, path, Some(range.end - start), meter)
            .await?;
        Ok(())
    }

    async fn full(
        &self,
        response: Response,
        output: &Path,
        progress: &(impl Fn(DownloadProgress) + Sync),
    ) -> Result<u64, MediaError> {
        let total = response.content_length();
        let meter = Meter::new(0, total, progress);
        let file = fs::File::create(output)
            .await
            .map_err(|error| MediaError::io("create media output", output, error))?;
        self.copy(response, file, output, total, &meter).await
    }

    async fn copy(
        &self,
        mut response: Response,
        mut file: fs::File,
        path: &Path,
        length: Option<u64>,
        meter: &Meter<'_, impl Fn(DownloadProgress)>,
    ) -> Result<u64, MediaError> {
        let mut downloaded = 0;
        let mut checked_head = false;
        while let Some(bytes) = response.chunk().await.map_err(stream_error)? {
            if !checked_head && !bytes.is_empty() {
                checked_head = true;
                if crate::hls::is_html_error_payload(&bytes) {
                    return Err(failure(
                        "media stream returned an HTML error page instead of media bytes",
                    ));
                }
            }
            if length.is_some_and(|size| downloaded + bytes.len() as u64 > size) {
                return Err(failure("oversized media range"));
            }
            for block in bytes.chunks(64 * 1024) {
                self.limiter.consume(block.len()).await;
                file.write_all(block)
                    .await
                    .map_err(|error| MediaError::io("write media range", path, error))?;
                file.flush()
                    .await
                    .map_err(|error| MediaError::io("flush media range", path, error))?;
                downloaded += block.len() as u64;
                meter.record(block.len() as u64);
            }
        }
        if downloaded == 0 {
            return Err(failure("media stream response was empty (0 bytes)"));
        }
        if length.is_some_and(|size| downloaded != size) {
            return Err(failure("incomplete media range"));
        }
        Ok(downloaded)
    }
}

async fn committed_checkpoint_bytes(checkpoint_dir: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(mut entries) = fs::read_dir(checkpoint_dir).await else {
        return 0;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".range"))
        {
            if let Ok(meta) = entry.metadata().await {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn representation(response: &Response, start: u64, end: u64) -> Result<Representation, MediaError> {
    let invalid = || failure("invalid Content-Range for direct media");
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err(invalid());
    }
    let raw = response
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("bytes "))
        .ok_or_else(invalid)?;
    let (span, total) = raw.split_once('/').ok_or_else(invalid)?;
    let (first, last) = span.split_once('-').ok_or_else(invalid)?;
    let total: u64 = total.parse().map_err(|_| invalid())?;
    if first.parse::<u64>() != Ok(start)
        || last.parse::<u64>() != Ok(end - 1)
        || total < end
        || response
            .content_length()
            .is_some_and(|len| len != end - start)
    {
        return Err(invalid());
    }
    let validator = response
        .headers()
        .get(ETAG)
        .and_then(|header| header.to_str().ok())
        .filter(|value| value.starts_with('"') && value.ends_with('"'))
        .or_else(|| {
            response
                .headers()
                .get(LAST_MODIFIED)
                .and_then(|header| header.to_str().ok())
        })
        .map(str::to_owned);
    Ok(Representation { total, validator })
}

struct Meter<'a, F> {
    bytes: AtomicU64,
    total: Option<u64>,
    saved: u64,
    start: Instant,
    callback: &'a F,
}

#[cfg(test)]
mod tests;

impl<'a, F: Fn(DownloadProgress)> Meter<'a, F> {
    fn new(saved: u64, total: Option<u64>, callback: &'a F) -> Self {
        Self {
            bytes: AtomicU64::new(saved),
            total,
            saved,
            start: Instant::now(),
            callback,
        }
    }

    fn record(&self, bytes: u64) {
        self.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.report();
    }

    fn report(&self) {
        let downloaded_bytes = self.bytes.load(Ordering::Relaxed);
        let speed = ((downloaded_bytes - self.saved) as f64
            / self.start.elapsed().as_secs_f64().max(0.001)) as u64;
        (self.callback)(DownloadProgress {
            downloaded_bytes,
            total_bytes: self.total,
            speed_bps: Some(speed),
            eta_seconds: self
                .total
                .and_then(|total| (speed > 0).then(|| (total - downloaded_bytes).div_ceil(speed))),
        });
    }
}
