//! Pure-Rust HLS (`.m3u8`) parser, AES-128 key decoder, and shared HLS/DASH
//! segment download resilience primitives.
//!
//! Provides:
//! - Trick-play / `#EXT-X-I-FRAME-STREAM-INF` / `#EXT-X-I-FRAMES-ONLY` filtering
//! - `Content-Encoding: gzip` / `deflate` decompression & 16-byte validation for HLS keys
//! - Bounded fault budget for skipping permanent HTTP 404/410 segments (`<= 5%` and `<= 10`)
//! - Empty (0-byte) and HTML error-page segment detection with automatic retry
//! - Progress-bounded expired URL refresh without a tiny artificial retry cap
//! - Final media container header & non-empty payload validation

use std::{
    future::Future,
    io::{self, Read},
    net::IpAddr,
    path::Path,
    sync::Arc,
    time::Duration,
};

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderName, HeaderValue, CONTENT_ENCODING},
    Client, StatusCode,
};
use serde::{Deserialize, Serialize};
use slipstream_protocol::{is_private_or_loopback_ip, validate_http_url};
use tokio::{fs, io::AsyncWriteExt};
use url::{Host, Url};

use crate::{
    args::{canonical_media_headers, ensure_default_user_agent_for_url, extension},
    MediaError,
};

/// Maximum accepted HLS encryption key response size after decompression (1 KiB).
const MAX_HLS_KEY_DECOMPRESSED_BYTES: usize = 1024;
/// Maximum retries for transient corrupt (0-byte / HTML) media segments.
pub const DEFAULT_MAX_SEGMENT_RETRIES: usize = 3;
/// Maximum absolute number of permanent 404/410 segments skipped in one stream.
pub const DEFAULT_MAX_SKIPPED_SEGMENTS: usize = 10;
/// Maximum percentage of permanent 404/410 segments skipped in one stream (5%).
pub const DEFAULT_MAX_SKIPPED_PERCENT: usize = 5;
/// Maximum consecutive permanent 404/410 segments before aborting as stream loss.
pub const DEFAULT_MAX_CONSECUTIVE_SKIPS: usize = 3;
/// Maximum total progress-advancing refreshes allowed on a long stream.
pub const DEFAULT_MAX_TOTAL_REFRESHES: usize = 64;
/// Maximum refreshes allowed without any forward progress before aborting.
pub const DEFAULT_MAX_STALLED_REFRESHES: usize = 1;

/// Tracks permanent HTTP 404 / 410 missing segments against a bounded fault budget.
#[derive(Debug, Clone)]
pub struct SegmentFaultBudget {
    total_segments: usize,
    max_skipped_absolute: usize,
    max_skipped_percent: usize,
    max_consecutive_skips: usize,
    skipped_total: usize,
    consecutive_skips: usize,
    succeeded_segments: usize,
}

impl SegmentFaultBudget {
    pub fn new(total_segments: usize) -> Self {
        Self {
            total_segments,
            max_skipped_absolute: DEFAULT_MAX_SKIPPED_SEGMENTS,
            max_skipped_percent: DEFAULT_MAX_SKIPPED_PERCENT,
            max_consecutive_skips: DEFAULT_MAX_CONSECUTIVE_SKIPS,
            skipped_total: 0,
            consecutive_skips: 0,
            succeeded_segments: 0,
        }
    }

    pub fn with_limits(
        total_segments: usize,
        max_skipped_absolute: usize,
        max_skipped_percent: usize,
        max_consecutive_skips: usize,
    ) -> Self {
        Self {
            total_segments,
            max_skipped_absolute,
            max_skipped_percent,
            max_consecutive_skips,
            skipped_total: 0,
            consecutive_skips: 0,
            succeeded_segments: 0,
        }
    }

    /// Records a successfully downloaded segment, resetting the consecutive miss streak.
    pub fn record_success(&mut self) {
        self.succeeded_segments += 1;
        self.consecutive_skips = 0;
    }

    /// Records a permanent HTTP 404/410 segment failure.
    ///
    /// Returns `Ok(())` when the segment can be safely skipped within budget,
    /// or `Err(MediaError::Stream(..))` when the fault budget or consecutive
    /// loss threshold is exceeded.
    pub fn record_permanent_missing(
        &mut self,
        segment_index: usize,
        status: StatusCode,
    ) -> Result<(), MediaError> {
        self.skipped_total += 1;
        self.consecutive_skips += 1;

        let max_by_percent = self.total_segments.saturating_mul(self.max_skipped_percent) / 100;
        let allowed_skips = self.max_skipped_absolute.min(max_by_percent);

        if self.total_segments == 0
            || self.skipped_total >= self.total_segments
            || self.consecutive_skips >= self.max_consecutive_skips
            || self.skipped_total > allowed_skips
        {
            return Err(MediaError::Stream(format!(
                "stream segment {segment_index} returned HTTP {status}; exceeded missing-segment fault budget ({}/{} skipped, {} consecutive)",
                self.skipped_total, self.total_segments, self.consecutive_skips
            )));
        }

        tracing::warn!(
            segment_index,
            status = %status,
            skipped = self.skipped_total,
            allowed = allowed_skips,
            total = self.total_segments,
            "skipping permanently missing media segment within fault budget"
        );
        Ok(())
    }

    pub fn skipped_count(&self) -> usize {
        self.skipped_total
    }

    pub fn succeeded_count(&self) -> usize {
        self.succeeded_segments
    }
}

/// Progress-bounded URL refresh tracker for long-running streams.
///
/// Allows refreshing expired URLs without a tiny artificial retry cap as long as
/// overall progress (bytes or segments) advances between refreshes, while failing
/// cleanly when a stream stops making forward progress.
#[derive(Debug, Clone)]
pub struct ProgressBoundedRefresh {
    last_progress: u64,
    total_refreshes: usize,
    stalled_refreshes: usize,
    max_total_refreshes: usize,
    max_stalled_refreshes: usize,
}

impl ProgressBoundedRefresh {
    pub fn new(initial_progress: u64) -> Self {
        Self {
            last_progress: initial_progress,
            total_refreshes: 0,
            stalled_refreshes: 0,
            max_total_refreshes: DEFAULT_MAX_TOTAL_REFRESHES,
            max_stalled_refreshes: DEFAULT_MAX_STALLED_REFRESHES,
        }
    }

    pub fn with_limits(
        initial_progress: u64,
        max_total_refreshes: usize,
        max_stalled_refreshes: usize,
    ) -> Self {
        Self {
            last_progress: initial_progress,
            total_refreshes: 0,
            stalled_refreshes: 0,
            max_total_refreshes,
            max_stalled_refreshes,
        }
    }

    /// Evaluates whether another expired-URL refresh is permitted given
    /// `current_progress` (total bytes or segments committed so far).
    pub fn allow_refresh(&mut self, current_progress: u64) -> bool {
        if self.total_refreshes >= self.max_total_refreshes {
            return false;
        }
        if current_progress > self.last_progress {
            self.last_progress = current_progress;
            self.stalled_refreshes = 0;
        } else {
            if self.stalled_refreshes >= self.max_stalled_refreshes {
                return false;
            }
            self.stalled_refreshes += 1;
        }
        self.total_refreshes += 1;
        true
    }

    pub fn total_refreshes(&self) -> usize {
        self.total_refreshes
    }
}

/// Returns `true` if `bytes` look like an HTML error page rather than binary media.
pub fn is_html_error_payload(bytes: &[u8]) -> bool {
    let mut slice = bytes;
    if let Some(stripped) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = stripped;
    }
    while let Some((&first, rest)) = slice.split_first() {
        if first.is_ascii_whitespace() {
            slice = rest;
        } else {
            break;
        }
    }
    if slice.is_empty() {
        return false;
    }
    let sample_len = slice.len().min(64);
    let prefix = String::from_utf8_lossy(&slice[..sample_len]).to_ascii_lowercase();
    prefix.starts_with("<!doctype html")
        || prefix.starts_with("<html")
        || prefix.starts_with("<head")
        || prefix.starts_with("<body")
        || prefix.starts_with("<title")
}

/// Validates a downloaded media segment payload, rejecting 0-byte responses and
/// HTML error pages so corrupt bytes are never written to disk.
pub fn validate_media_segment_bytes(bytes: &[u8]) -> Result<(), MediaError> {
    if bytes.is_empty() {
        return Err(MediaError::Stream(
            "media segment response was empty (0 bytes)".into(),
        ));
    }
    if is_html_error_payload(bytes) {
        return Err(MediaError::Stream(
            "media segment returned an HTML error page instead of media bytes".into(),
        ));
    }
    Ok(())
}

/// Validates that a final downloaded/muxed media file is non-empty, is not an
/// HTML error payload, and starts with a recognized container header for its
/// file extension.
pub fn validate_media_output_file(path: &Path) -> Result<(), MediaError> {
    let metadata = std::fs::metadata(path)
        .map_err(|err| MediaError::io("inspect final media output", path, err))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(MediaError::Stream(format!(
            "final media file is empty (0 bytes): {}",
            path.display()
        )));
    }
    let mut file = std::fs::File::open(path)
        .map_err(|err| MediaError::io("open final media output", path, err))?;
    let mut header = [0u8; 512];
    let read = file
        .read(&mut header)
        .map_err(|err| MediaError::io("read final media header", path, err))?;
    validate_media_container_header(path, &header[..read])
}

/// Validates container header magic bytes for a media file given its path and
/// leading bytes.
pub fn validate_media_container_header(path: &Path, head: &[u8]) -> Result<(), MediaError> {
    if head.is_empty() {
        return Err(MediaError::Stream("media output is empty (0 bytes)".into()));
    }
    if is_html_error_payload(head) {
        return Err(MediaError::Stream(
            "media output contains an HTML error page instead of valid media".into(),
        ));
    }
    let ext = extension(path);
    let valid = match ext.as_str() {
        "mp4" | "m4a" | "m4v" | "mov" => is_isobmff_header(head),
        "mkv" | "webm" | "mka" => head.len() >= 4 && head[0..4] == [0x1A, 0x45, 0xDF, 0xA3],
        "ts" | "m2ts" => is_mpegts_header(head),
        "mp3" => {
            head.starts_with(b"ID3")
                || (head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0)
        }
        "flac" => head.starts_with(b"fLaC"),
        "ogg" | "oga" | "opus" => head.starts_with(b"OggS"),
        "wav" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WAVE",
        "avi" => head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"AVI ",
        "aac" => {
            head.starts_with(b"ID3")
                || head.starts_with(b"ADIF")
                || (head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xF0) == 0xF0)
        }
        "flv" => head.starts_with(b"FLV"),
        _ => true,
    };
    if !valid {
        return Err(MediaError::Stream(format!(
            "media output has an invalid .{ext} container header"
        )));
    }
    Ok(())
}

fn is_isobmff_header(head: &[u8]) -> bool {
    if head.len() < 8 {
        return false;
    }
    matches!(
        &head[4..8],
        b"ftyp" | b"styp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"moof"
    )
}

fn is_mpegts_header(head: &[u8]) -> bool {
    if head.first() == Some(&0x47) {
        return head.len() < 189 || head[188] == 0x47;
    }
    if head.len() >= 5 && head[4] == 0x47 {
        return head.len() < 197 || head[196] == 0x47;
    }
    false
}

/// A playable variant stream from an HLS master playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsVariant {
    pub uri: String,
    pub bandwidth: Option<u64>,
    pub resolution: Option<(u32, u32)>,
    pub codecs: Option<String>,
    pub frame_rate: Option<f32>,
    pub audio_group: Option<String>,
}

/// Parsed HLS master playlist with trick-play / I-frame-only playlists excluded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsMasterPlaylist {
    pub variants: Vec<HlsVariant>,
    pub skipped_iframe_playlists: usize,
}

/// Parsed `#EXT-X-KEY` encryption directive from an HLS media playlist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HlsKey {
    pub method: String,
    pub uri: Option<String>,
    pub iv: Option<String>,
}

/// A single media segment entry from an HLS media playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsSegment {
    pub uri: String,
    pub duration_seconds: f64,
    pub key: Option<HlsKey>,
}

/// Parsed HLS media playlist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HlsMediaPlaylist {
    pub init_segment_uri: Option<String>,
    pub segments: Vec<HlsSegment>,
    pub is_endlist: bool,
}

/// Parses an HLS master playlist, skipping `#EXT-X-I-FRAME-STREAM-INF` and
/// trick-play preview playlists so only playable variants are selected.
pub fn parse_hls_master_playlist(
    content: &str,
    base_url: &str,
) -> Result<HlsMasterPlaylist, MediaError> {
    parse_hls_master_playlist_with_loopback(content, base_url, false)
}

pub(crate) fn parse_hls_master_playlist_with_loopback(
    content: &str,
    base_url: &str,
    allow_loopback: bool,
) -> Result<HlsMasterPlaylist, MediaError> {
    let base = validate_hls_url(base_url, allow_loopback)?;
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut variants = Vec::new();
    let mut skipped_iframe_playlists = 0usize;
    let mut pending_attrs: Option<Vec<(String, String)>> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("#EXT-X-I-FRAME-STREAM-INF:") {
            skipped_iframe_playlists += 1;
            pending_attrs = None;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-SESSION-KEY:") {
            let attrs = parse_hls_attributes(rest);
            reject_drm_hls_key(&attrs)?;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let attrs = parse_hls_attributes(rest);
            let is_trick = attrs.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("CHARACTERISTICS")
                    && (v.to_ascii_lowercase().contains("trick")
                        || v.to_ascii_lowercase().contains("iframe"))
            });
            if is_trick {
                skipped_iframe_playlists += 1;
                pending_attrs = None;
            } else {
                pending_attrs = Some(attrs);
            }
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(attrs) = pending_attrs.take() {
            let resolved = resolve_hls_uri(&base, line, allow_loopback)?;
            let bandwidth = attr_value(&attrs, "BANDWIDTH").and_then(|v| v.parse::<u64>().ok());
            let resolution = attr_value(&attrs, "RESOLUTION").and_then(parse_resolution);
            let codecs = attr_value(&attrs, "CODECS").map(str::to_owned);
            let frame_rate = attr_value(&attrs, "FRAME-RATE").and_then(|v| v.parse::<f32>().ok());
            let audio_group = attr_value(&attrs, "AUDIO").map(str::to_owned);
            variants.push(HlsVariant {
                uri: resolved.to_string(),
                bandwidth,
                resolution,
                codecs,
                frame_rate,
                audio_group,
            });
        }
    }

    variants.sort_by(|a, b| {
        b.resolution
            .map(|(_, h)| h)
            .cmp(&a.resolution.map(|(_, h)| h))
            .then_with(|| b.bandwidth.cmp(&a.bandwidth))
    });

    Ok(HlsMasterPlaylist {
        variants,
        skipped_iframe_playlists,
    })
}

/// Parses an HLS media playlist, rejecting `#EXT-X-I-FRAMES-ONLY` trick-play
/// playlists.
pub fn parse_hls_media_playlist(
    content: &str,
    base_url: &str,
) -> Result<HlsMediaPlaylist, MediaError> {
    parse_hls_media_playlist_with_loopback(content, base_url, false)
}

pub(crate) fn parse_hls_media_playlist_with_loopback(
    content: &str,
    base_url: &str,
    allow_loopback: bool,
) -> Result<HlsMediaPlaylist, MediaError> {
    let base = validate_hls_url(base_url, allow_loopback)?;
    let text = content.strip_prefix('\u{feff}').unwrap_or(content);
    let mut init_segment_uri = None;
    let mut segments = Vec::new();
    let mut is_endlist = false;
    let mut current_key: Option<HlsKey> = None;
    let mut pending_duration: Option<f64> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line == "#EXT-X-I-FRAMES-ONLY" {
            return Err(MediaError::argument(
                "HLS media playlist",
                "I-frame-only trick-play playlists are not playable streams",
            ));
        }
        if line == "#EXT-X-ENDLIST" {
            is_endlist = true;
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = parse_hls_attributes(rest);
            if let Some(uri) = attr_value(&attrs, "URI") {
                init_segment_uri = Some(resolve_hls_uri(&base, uri, allow_loopback)?.to_string());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = parse_hls_attributes(rest);
            reject_drm_hls_key(&attrs)?;
            let method = attr_value(&attrs, "METHOD").unwrap_or("NONE").to_owned();
            if method.eq_ignore_ascii_case("NONE") {
                current_key = None;
            } else {
                let uri = match attr_value(&attrs, "URI") {
                    Some(raw_uri) => {
                        Some(resolve_hls_uri(&base, raw_uri, allow_loopback)?.to_string())
                    }
                    None => None,
                };
                let iv = attr_value(&attrs, "IV").map(str::to_owned);
                current_key = Some(HlsKey { method, uri, iv });
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            let dur_str = rest.split(',').next().unwrap_or("0").trim();
            pending_duration = Some(dur_str.parse::<f64>().unwrap_or(0.0).max(0.0));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }
        if let Some(duration_seconds) = pending_duration.take() {
            let resolved = resolve_hls_uri(&base, line, allow_loopback)?;
            segments.push(HlsSegment {
                uri: resolved.to_string(),
                duration_seconds,
                key: current_key.clone(),
            });
        }
    }

    Ok(HlsMediaPlaylist {
        init_segment_uri,
        segments,
        is_endlist,
    })
}

/// Decompresses an HLS AES-128 encryption key response when encoded with
/// `Content-Encoding: gzip` or `deflate` (using `flate2`), and validates that
/// the resulting key is exactly 16 bytes.
pub fn decode_hls_key_response(
    raw_bytes: &[u8],
    content_encoding: Option<&str>,
) -> Result<[u8; 16], MediaError> {
    let encoding = content_encoding
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    let decoded = match encoding.as_str() {
        "gzip" | "x-gzip" => decompress_bounded(GzDecoder::new(raw_bytes), "gzip")?,
        "deflate" => match decompress_bounded(ZlibDecoder::new(raw_bytes), "deflate") {
            Ok(bytes) => bytes,
            Err(_) => decompress_bounded(DeflateDecoder::new(raw_bytes), "deflate")?,
        },
        "" | "identity" => {
            // Fallback: handle servers that omit the header but still gzip-encode the key.
            if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1F && raw_bytes[1] == 0x8B {
                decompress_bounded(GzDecoder::new(raw_bytes), "gzip")?
            } else {
                raw_bytes.to_vec()
            }
        }
        other => {
            return Err(MediaError::Stream(format!(
                "unsupported HLS key Content-Encoding: {other}"
            )));
        }
    };

    if decoded.len() != 16 {
        return Err(MediaError::Stream(format!(
            "invalid HLS AES-128 key length: expected 16 bytes, got {}",
            decoded.len()
        )));
    }
    let mut key = [0u8; 16];
    key.copy_from_slice(&decoded);
    Ok(key)
}

fn decompress_bounded(mut decoder: impl Read, label: &str) -> Result<Vec<u8>, MediaError> {
    let mut out = Vec::with_capacity(32);
    decoder
        .by_ref()
        .take((MAX_HLS_KEY_DECOMPRESSED_BYTES + 1) as u64)
        .read_to_end(&mut out)
        .map_err(|err| {
            MediaError::Stream(format!("failed to decompress {label} HLS key: {err}"))
        })?;
    if out.len() > MAX_HLS_KEY_DECOMPRESSED_BYTES {
        return Err(MediaError::Stream(format!(
            "decompressed {label} HLS key exceeded maximum allowed size"
        )));
    }
    Ok(out)
}

/// Fetches and decodes an HLS AES-128 key from an SSRF-validated HTTP(S) URL.
pub async fn fetch_hls_key(
    key_url: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Result<[u8; 16], MediaError> {
    fetch_hls_key_with_loopback(key_url, headers, false).await
}

pub(crate) async fn fetch_hls_key_with_loopback(
    key_url: &str,
    headers: &std::collections::HashMap<String, String>,
    allow_loopback: bool,
) -> Result<[u8; 16], MediaError> {
    let parsed = validate_hls_url(key_url, allow_loopback)?;
    let client = build_hls_client(allow_loopback)?;
    let header_map = build_header_map(key_url, headers)?;

    let response = client
        .get(parsed)
        .headers(header_map)
        .send()
        .await
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))?;

    if response.status() != StatusCode::OK {
        return Err(MediaError::Stream(format!(
            "HLS key request failed with HTTP {}",
            response.status()
        )));
    }
    let encoding = response
        .headers()
        .get(CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let raw = response
        .bytes()
        .await
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))?;
    decode_hls_key_response(&raw, encoding.as_deref())
}

/// Summary returned after a resilient segmented download (HLS or DASH).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentedDownloadReport {
    pub bytes_written: u64,
    pub segments_downloaded: usize,
    pub segments_skipped: usize,
    pub refreshes_used: usize,
}

/// Downloads a sequence of segment URLs (with optional initialization segment)
/// into `output_path` using:
/// - Bounded fault budget for permanent 404/410 segments
/// - Automatic retry on 0-byte or HTML error-page segments
/// - Progress-bounded URL refresh on HTTP 403/410 when `refresh_segments` is provided
/// - Final container/payload validation before returning `Ok`
pub async fn download_segments_resilient<Refresh, RefreshFut>(
    init_url: Option<String>,
    mut segment_urls: Vec<String>,
    output_path: &Path,
    headers: &std::collections::HashMap<String, String>,
    mut refresh_segments: Refresh,
) -> Result<SegmentedDownloadReport, MediaError>
where
    Refresh: FnMut(usize) -> RefreshFut,
    RefreshFut: Future<Output = Result<Option<Vec<String>>, MediaError>>,
{
    download_segments_resilient_with_loopback(
        init_url,
        &mut segment_urls,
        output_path,
        headers,
        &mut refresh_segments,
        false,
    )
    .await
}

pub(crate) async fn download_segments_resilient_with_loopback<Refresh, RefreshFut>(
    init_url: Option<String>,
    segment_urls: &mut Vec<String>,
    output_path: &Path,
    headers: &std::collections::HashMap<String, String>,
    refresh_segments: &mut Refresh,
    allow_loopback: bool,
) -> Result<SegmentedDownloadReport, MediaError>
where
    Refresh: FnMut(usize) -> RefreshFut,
    RefreshFut: Future<Output = Result<Option<Vec<String>>, MediaError>>,
{
    if segment_urls.is_empty() {
        return Err(MediaError::NoMedia);
    }

    let client = build_hls_client(allow_loopback)?;
    let mut file = fs::File::create(output_path)
        .await
        .map_err(|err| MediaError::io("create segmented media output", output_path, err))?;

    let mut bytes_written = 0u64;
    if let Some(init) = init_url.as_deref() {
        let bytes = fetch_valid_segment_bytes(&client, init, headers, allow_loopback)
            .await
            .map_err(SegmentFetchError::into_media_error)?;
        file.write_all(&bytes)
            .await
            .map_err(|err| MediaError::io("write init segment", output_path, err))?;
        bytes_written = bytes_written.saturating_add(bytes.len() as u64);
    }

    let mut budget = SegmentFaultBudget::new(segment_urls.len());
    let mut refresh_tracker = ProgressBoundedRefresh::new(0);
    let mut index = 0usize;

    while index < segment_urls.len() {
        let url = segment_urls[index].clone();
        match fetch_valid_segment_bytes(&client, &url, headers, allow_loopback).await {
            Ok(bytes) => {
                file.write_all(&bytes)
                    .await
                    .map_err(|err| MediaError::io("write media segment", output_path, err))?;
                bytes_written = bytes_written.saturating_add(bytes.len() as u64);
                budget.record_success();
                index += 1;
            }
            Err(SegmentFetchError::PermanentMissing(status)) => {
                // On 410 Gone, try refreshing expired segment URLs first if progress allows.
                if status == StatusCode::GONE && refresh_tracker.allow_refresh(index as u64) {
                    if let Some(new_urls) = refresh_segments(index).await? {
                        if new_urls.len() > index {
                            *segment_urls = new_urls;
                            continue;
                        }
                    }
                }
                budget.record_permanent_missing(index, status)?;
                index += 1;
            }
            Err(SegmentFetchError::Expired) => {
                if refresh_tracker.allow_refresh(index as u64) {
                    if let Some(new_urls) = refresh_segments(index).await? {
                        if new_urls.len() > index {
                            *segment_urls = new_urls;
                            continue;
                        }
                    }
                }
                return Err(MediaError::ExpiredStream);
            }
            Err(SegmentFetchError::Fatal(err)) => return Err(err),
        }
    }

    file.flush()
        .await
        .map_err(|err| MediaError::io("flush segmented media output", output_path, err))?;
    drop(file);

    if budget.succeeded_count() == 0 || bytes_written == 0 {
        return Err(MediaError::NoMedia);
    }
    validate_media_output_file(output_path)?;

    Ok(SegmentedDownloadReport {
        bytes_written,
        segments_downloaded: budget.succeeded_count(),
        segments_skipped: budget.skipped_count(),
        refreshes_used: refresh_tracker.total_refreshes(),
    })
}

enum SegmentFetchError {
    PermanentMissing(StatusCode),
    Expired,
    Fatal(MediaError),
}

impl SegmentFetchError {
    fn into_media_error(self) -> MediaError {
        match self {
            Self::PermanentMissing(status) => {
                MediaError::Stream(format!("media initialization segment HTTP {status}"))
            }
            Self::Expired => MediaError::ExpiredStream,
            Self::Fatal(err) => err,
        }
    }
}

impl From<MediaError> for SegmentFetchError {
    fn from(err: MediaError) -> Self {
        Self::Fatal(err)
    }
}

async fn fetch_valid_segment_bytes(
    client: &Client,
    url: &str,
    headers: &std::collections::HashMap<String, String>,
    allow_loopback: bool,
) -> Result<Vec<u8>, SegmentFetchError> {
    let parsed = validate_hls_url(url, allow_loopback)?;
    let header_map = build_header_map(url, headers)?;

    for attempt in 0..=DEFAULT_MAX_SEGMENT_RETRIES {
        let response = match client
            .get(parsed.clone())
            .headers(header_map.clone())
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(err) if attempt < DEFAULT_MAX_SEGMENT_RETRIES => {
                tracing::debug!(attempt, error = %err.without_url(), "retrying segment after transport error");
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                continue;
            }
            Err(err) => return Err(MediaError::Stream(err.without_url().to_string()).into()),
        };

        let status = response.status();
        match status {
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(SegmentFetchError::PermanentMissing(status));
            }
            StatusCode::FORBIDDEN => {
                return Err(SegmentFetchError::Expired);
            }
            s if s.is_server_error() && attempt < DEFAULT_MAX_SEGMENT_RETRIES => {
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
                continue;
            }
            s if !s.is_success() => {
                return Err(MediaError::Stream(format!("media segment HTTP {s}")).into());
            }
            _ => {}
        }

        let body = response
            .bytes()
            .await
            .map_err(|err| MediaError::Stream(err.without_url().to_string()))?;

        match validate_media_segment_bytes(&body) {
            Ok(()) => return Ok(body.to_vec()),
            Err(err) if attempt < DEFAULT_MAX_SEGMENT_RETRIES => {
                tracing::warn!(attempt, %err, "retrying corrupt/empty media segment");
                tokio::time::sleep(Duration::from_millis(50 * (attempt as u64 + 1))).await;
            }
            Err(err) => return Err(err.into()),
        }
    }

    Err(MediaError::Stream("media segment retries exhausted".into()).into())
}

fn parse_hls_attributes(input: &str) -> Vec<(String, String)> {
    let mut attrs = Vec::new();
    let mut chars = input.chars().peekable();
    while chars.peek().is_some() {
        while chars.peek().is_some_and(|c| c.is_whitespace() || *c == ',') {
            chars.next();
        }
        let mut key = String::new();
        while let Some(&ch) = chars.peek() {
            if ch == '=' {
                chars.next();
                break;
            }
            key.push(ch);
            chars.next();
        }
        let key = key.trim().to_owned();
        if key.is_empty() {
            break;
        }
        let mut value = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            for ch in chars.by_ref() {
                if ch == '"' {
                    break;
                }
                value.push(ch);
            }
        } else {
            while let Some(&ch) = chars.peek() {
                if ch == ',' {
                    chars.next();
                    break;
                }
                value.push(ch);
                chars.next();
            }
        }
        attrs.push((key, value.trim().to_owned()));
    }
    attrs
}

fn reject_drm_hls_key(attrs: &[(String, String)]) -> Result<(), MediaError> {
    let method = attr_value(attrs, "METHOD")
        .unwrap_or("NONE")
        .trim()
        .to_ascii_uppercase();
    if method == "SAMPLE-AES"
        || method == "SAMPLE-AES-CTR"
        || method == "SAMPLE-AES-CENC"
        || method.starts_with("SAMPLE-AES")
    {
        return Err(MediaError::drm_protected(&format!(
            "HLS encryption METHOD={method}"
        )));
    }
    if let Some(raw_keyformat) = attr_value(attrs, "KEYFORMAT") {
        let keyformat = raw_keyformat.trim().to_ascii_lowercase();
        if !keyformat.is_empty() && keyformat != "identity" {
            const DRM_KEYFORMATS: &[&str] = &[
                "com.apple.streamingkeydelivery",
                "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed",
                "com.microsoft.playready",
                "9a04f079-9840-4286-ab92-e65be0885f95",
                "94ce86fb-07ff-4f43-adb8-93d2fa968ca2",
                "29701fe4-3cc7-4a34-8c5b-ae90c7439a47",
                "e2719d58-a985-b3c9-781a-b030af78d30e",
                "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b",
                "5e629af5-38da-4063-8977-97ffbd9902d4",
                "urn:uuid:",
                "streamingkeydelivery",
                "widevine",
                "playready",
                "fairplay",
                "clearkey",
                "marlin",
                "primetime",
                "drm",
            ];
            if DRM_KEYFORMATS
                .iter()
                .any(|marker| keyformat.contains(marker))
            {
                return Err(MediaError::drm_protected(&format!(
                    "HLS DRM KEYFORMAT={raw_keyformat}"
                )));
            }
        }
    }
    Ok(())
}

fn attr_value<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn parse_resolution(raw: &str) -> Option<(u32, u32)> {
    let (w, h) = raw.split_once(['x', 'X'])?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

fn resolve_hls_uri(base: &Url, uri: &str, allow_loopback: bool) -> Result<Url, MediaError> {
    let joined = base
        .join(uri.trim())
        .map_err(|_| MediaError::argument("HLS URI", "invalid relative or absolute URI"))?;
    validate_hls_url(joined.as_str(), allow_loopback)
}

#[derive(Debug)]
struct HlsCheckedDns(bool);

impl Resolve for HlsCheckedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| allowed_ip(address.ip(), allow_loopback))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("blocked HLS destination").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn allowed_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    !is_private_or_loopback_ip(ip) || (allow_loopback && ip.is_loopback())
}

fn build_hls_client(allow_loopback: bool) -> Result<Client, MediaError> {
    Client::builder()
        .no_proxy()
        .no_gzip()
        .no_deflate()
        .no_brotli()
        .no_zstd()
        .referer(false)
        .dns_resolver(Arc::new(HlsCheckedDns(allow_loopback)))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            let previous = attempt.previous().last();
            if attempt.previous().len() >= 6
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
                return attempt.error("blocked HLS redirect");
            }
            attempt.follow()
        }))
        .build()
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))
}

fn build_header_map(
    url: &str,
    headers: &std::collections::HashMap<String, String>,
) -> Result<HeaderMap, MediaError> {
    let effective = ensure_default_user_agent_for_url(url, headers);
    let canonical = canonical_media_headers(&effective)?;
    let mut map = HeaderMap::new();
    for (name, value) in canonical {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            map.insert(name, value);
        }
    }
    Ok(map)
}

fn validate_hls_url(raw: &str, allow_loopback: bool) -> Result<Url, MediaError> {
    let url = validate_http_url(raw)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(MediaError::argument(
            "HLS URL",
            "embedded credentials are not allowed",
        ));
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if !allowed_ip(IpAddr::V4(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "HLS URL",
                "private or loopback IP address is blocked",
            ));
        }
        Some(Host::Ipv6(ip)) if !allowed_ip(IpAddr::V6(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "HLS URL",
                "private or loopback IP address is blocked",
            ));
        }
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if !allow_loopback
                && (lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local"))
            {
                return Err(MediaError::argument("HLS URL", "local hostname is blocked"));
            }
        }
        None => {
            return Err(MediaError::argument("HLS URL", "URL must have a host"));
        }
        _ => {}
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{
        write::{GzEncoder, ZlibEncoder},
        Compression,
    };
    use std::{
        collections::HashMap,
        io::Write,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use uuid::Uuid;

    #[test]
    fn master_playlist_skips_iframe_and_trickplay_streams() {
        let m3u8 = "\
#EXTM3U
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=86000,URI=\"iframe_only.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=120000,CHARACTERISTICS=\"public.accessibility.trickplay\"
trick.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f,mp4a.40.2\"
720p.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS=\"avc1.640028,mp4a.40.2\"
1080p.m3u8
";
        let parsed =
            parse_hls_master_playlist(m3u8, "https://cdn.example.com/live/master.m3u8").unwrap();
        assert_eq!(parsed.skipped_iframe_playlists, 2);
        assert_eq!(parsed.variants.len(), 2);
        assert_eq!(
            parsed.variants[0].uri,
            "https://cdn.example.com/live/1080p.m3u8"
        );
        assert_eq!(
            parsed.variants[1].uri,
            "https://cdn.example.com/live/720p.m3u8"
        );
    }

    #[test]
    fn media_playlist_rejects_iframes_only() {
        let m3u8 = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-I-FRAMES-ONLY
#EXTINF:4.0,
seg0.ts
#EXT-X-ENDLIST
";
        let err =
            parse_hls_media_playlist(m3u8, "https://cdn.example.com/iframe.m3u8").unwrap_err();
        assert!(matches!(err, MediaError::InvalidArgument { .. }));
    }

    #[test]
    fn hls_rejects_sample_aes_and_drm_keyformats_but_allows_standard_aes128() {
        let base = "https://cdn.example.com/stream/playlist.m3u8";
        let drm_keys = [
            r#"#EXT-X-KEY:METHOD=SAMPLE-AES,URI="https://cdn.example.com/k.key""#,
            r#"#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI="data:text/plain;base64,AAAA",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed""#,
            r#"#EXT-X-KEY:METHOD=SAMPLE-AES-CENC,URI="https://cdn.example.com/k.key""#,
            r#"#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://keys.example.com/asset/1",KEYFORMAT="com.apple.streamingkeydelivery",KEYFORMATVERSIONS="1""#,
            r#"#EXT-X-KEY:METHOD=AES-128,URI="https://cdn.example.com/k.key",KEYFORMAT="com.microsoft.playready""#,
            r#"#EXT-X-KEY:METHOD=AES-128,URI="data:text/plain;base64,AAAA",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed""#,
        ];
        for key_line in drm_keys {
            let playlist = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:4\n{key_line}\n#EXTINF:4.0,\nseg0.ts\n#EXT-X-ENDLIST\n"
            );
            let err = parse_hls_media_playlist(&playlist, base).unwrap_err();
            assert!(
                matches!(err, MediaError::DrmProtected(ref msg) if msg == crate::DRM_PROTECTED_MESSAGE),
                "expected DrmProtected for {key_line}, got {err:?}"
            );
        }

        // Master playlist #EXT-X-SESSION-KEY DRM is also rejected.
        let master_drm = "\
#EXTM3U
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI=\"skd://keys.example.com/1\",KEYFORMAT=\"com.apple.streamingkeydelivery\"
#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION=1280x720
720p.m3u8
";
        let err = parse_hls_master_playlist(master_drm, base).unwrap_err();
        assert!(matches!(err, MediaError::DrmProtected(_)));

        // Standard AES-128 (with no KEYFORMAT or KEYFORMAT="identity") and NONE remain accepted.
        let clear_aes = "\
#EXTM3U
#EXT-X-TARGETDURATION:4
#EXT-X-KEY:METHOD=AES-128,URI=\"https://cdn.example.com/key.bin\",KEYFORMAT=\"identity\"
#EXTINF:4.0,
seg0.ts
#EXT-X-KEY:METHOD=NONE
#EXTINF:4.0,
seg1.ts
#EXT-X-ENDLIST
";
        let parsed = parse_hls_media_playlist(clear_aes, base).unwrap();
        assert_eq!(parsed.segments.len(), 2);
        assert_eq!(
            parsed.segments[0].key.as_ref().map(|k| k.method.as_str()),
            Some("AES-128")
        );
        assert!(parsed.segments[1].key.is_none());
    }

    #[test]
    fn decodes_gzip_and_deflate_hls_aes128_keys_and_rejects_bad_lengths() {
        let key = *b"0123456789abcdef";

        // Raw identity key
        assert_eq!(decode_hls_key_response(&key, None).unwrap(), key);

        // Gzip-encoded key
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&key).unwrap();
        let gz_bytes = gz.finish().unwrap();
        assert_eq!(
            decode_hls_key_response(&gz_bytes, Some("gzip")).unwrap(),
            key
        );

        // Deflate (zlib) encoded key
        let mut zl = ZlibEncoder::new(Vec::new(), Compression::default());
        zl.write_all(&key).unwrap();
        let zl_bytes = zl.finish().unwrap();
        assert_eq!(
            decode_hls_key_response(&zl_bytes, Some("deflate")).unwrap(),
            key
        );

        // Wrong key length rejected
        assert!(decode_hls_key_response(b"too-short", None).is_err());
    }

    #[test]
    fn fault_budget_skips_isolated_404_and_aborts_on_consecutive_or_excess_loss() {
        let mut budget = SegmentFaultBudget::new(20);
        // 1/20 = 5% -> allowed
        assert!(budget
            .record_permanent_missing(3, StatusCode::NOT_FOUND)
            .is_ok());
        budget.record_success();
        // 2/20 = 10% -> exceeds 5% budget
        assert!(budget
            .record_permanent_missing(7, StatusCode::NOT_FOUND)
            .is_err());

        // Consecutive misses abort even on a huge stream (1000 segments, 10 allowed).
        let mut big = SegmentFaultBudget::new(1000);
        assert!(big
            .record_permanent_missing(1, StatusCode::NOT_FOUND)
            .is_ok());
        assert!(big
            .record_permanent_missing(2, StatusCode::NOT_FOUND)
            .is_ok());
        // 3rd consecutive miss -> abort!
        assert!(big
            .record_permanent_missing(3, StatusCode::NOT_FOUND)
            .is_err());
    }

    #[test]
    fn progress_bounded_refresh_allows_many_refreshes_when_advancing_and_stops_when_stalled() {
        let mut tracker = ProgressBoundedRefresh::new(0);
        // 10 refreshes across a long video where progress advances each time.
        for step in 1..=10 {
            assert!(tracker.allow_refresh(step * 100));
        }
        // Now stalled at 1000: 1 stalled refresh allowed, 2nd rejected.
        assert!(tracker.allow_refresh(1000));
        assert!(!tracker.allow_refresh(1000));
    }

    #[test]
    fn validates_media_container_headers_and_rejects_html_and_empty() {
        assert!(validate_media_segment_bytes(b"").is_err());
        assert!(validate_media_segment_bytes(b"  <!DOCTYPE html><html>error</html>").is_err());
        assert!(validate_media_segment_bytes(b"<HTML><body>502</body></HTML>").is_err());
        assert!(validate_media_segment_bytes(&[0x47, 0x40, 0x00, 0x10]).is_ok());

        assert!(
            validate_media_container_header(Path::new("out.mp4"), b"\x00\x00\x00\x18ftypisom")
                .is_ok()
        );
        assert!(validate_media_container_header(Path::new("out.mp4"), b"<!DOCTYPE html>").is_err());
        assert!(validate_media_container_header(
            Path::new("out.mkv"),
            &[0x1A, 0x45, 0xDF, 0xA3, 0x9F]
        )
        .is_ok());
        assert!(validate_media_container_header(Path::new("out.ts"), &[0x47, 0x00, 0x11]).is_ok());
    }

    #[tokio::test]
    async fn resilient_segment_downloader_skips_404_retries_html_and_refreshes_expired() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seg2_hits = Arc::new(AtomicUsize::new(0));
        let seg2_counter = Arc::clone(&seg2_hits);
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let seg2_counter = Arc::clone(&seg2_counter);
                tokio::spawn(async move {
                    let (read, mut write) = socket.into_split();
                    let mut lines = BufReader::new(read).lines();
                    let Some(req) = lines.next_line().await.unwrap() else {
                        return;
                    };
                    while let Ok(Some(line)) = lines.next_line().await {
                        if line.is_empty() {
                            break;
                        }
                    }
                    let path = req.split_whitespace().nth(1).unwrap_or("/");
                    if path == "/seg-5.ts" {
                        // Permanent 404 (1 of 20 = 5%, within budget).
                        write
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await
                            .unwrap();
                    } else if path == "/seg-2.ts" {
                        // First hit returns HTML error page, second returns 0 bytes, third returns valid TS.
                        let hit = seg2_counter.fetch_add(1, Ordering::SeqCst);
                        if hit == 0 {
                            let body = b"<!DOCTYPE html><html>502 Bad Gateway</html>";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            write.write_all(hdr.as_bytes()).await.unwrap();
                            write.write_all(body).await.unwrap();
                        } else if hit == 1 {
                            write
                                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await
                                .unwrap();
                        } else {
                            let mut ts = vec![0u8; 188];
                            ts[0] = 0x47;
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                ts.len()
                            );
                            write.write_all(hdr.as_bytes()).await.unwrap();
                            write.write_all(&ts).await.unwrap();
                        }
                    } else if path == "/seg-10.ts?tok=old" {
                        write
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await
                            .unwrap();
                    } else {
                        let mut ts = vec![0u8; 188];
                        ts[0] = 0x47;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            ts.len()
                        );
                        write.write_all(hdr.as_bytes()).await.unwrap();
                        write.write_all(&ts).await.unwrap();
                    }
                });
            }
        });

        let mut urls: Vec<String> = (0..20)
            .map(|i| {
                if i == 10 {
                    format!("http://{addr}/seg-10.ts?tok=old")
                } else {
                    format!("http://{addr}/seg-{i}.ts")
                }
            })
            .collect();
        let out_path = std::env::temp_dir().join(format!("slipstream-hls-{}.ts", Uuid::new_v4()));
        let report = download_segments_resilient_with_loopback(
            None,
            &mut urls,
            &out_path,
            &HashMap::new(),
            &mut |_idx| async move {
                let refreshed: Vec<String> = (0..20)
                    .map(|i| format!("http://{addr}/seg-{i}.ts?tok=new"))
                    .collect();
                Ok(Some(refreshed))
            },
            true,
        )
        .await
        .unwrap();

        assert_eq!(report.segments_downloaded, 19);
        assert_eq!(report.segments_skipped, 1);
        assert_eq!(report.refreshes_used, 1);
        assert_eq!(report.bytes_written, 19 * 188);
        assert_eq!(seg2_hits.load(Ordering::SeqCst), 3);

        server.abort();
        let _ = std::fs::remove_file(&out_path);
    }
}
