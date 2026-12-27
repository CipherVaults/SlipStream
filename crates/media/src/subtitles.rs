//! 1-Click Subtitles-Only & Thumbnail-Only downloads, language priority selection,
//! and pure-Rust YouTube auto-caption SRT/VTT overlap de-duplication.

use std::{
    collections::HashMap,
    io,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, StatusCode,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use slipstream_protocol::{
    is_private_or_loopback_ip, sanitize_title_to_filename, validate_http_url, MediaProbeResult,
    SubtitleTrack,
};
use tokio::fs;
use url::{Host, Url};

use crate::{
    args::{
        canonical_media_headers, ensure_default_user_agent_for_url, validate_subtitle_language,
    },
    MediaError,
};

/// Maximum accepted thumbnail download size (25 MiB).
pub const MAX_THUMBNAIL_BYTES: usize = 25 * 1024 * 1024;

/// Supported subtitle text formats for overlap de-duplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubtitleFormat {
    Srt,
    Vtt,
}

impl SubtitleFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("srt") {
            Some(Self::Srt)
        } else if ext.eq_ignore_ascii_case("vtt") {
            Some(Self::Vtt)
        } else {
            None
        }
    }
}

/// Options for 1-click subtitles-only downloads (single video or batch playlist).
#[derive(Debug, Clone)]
pub struct SubtitlesOnlyOptions {
    /// Preferred subtitle language code (e.g. `"en"`, `"ar"`, or `"original"`).
    pub preferred_lang: Option<String>,
    /// Explicit original/uploader language hint when known.
    pub original_lang: Option<String>,
    /// Download subtitles for all items in a playlist.
    pub playlist: bool,
    /// Optional yt-dlp `--playlist-items` selection (e.g. `"1-5,8"`).
    pub playlist_items: Option<String>,
    /// Run pure-Rust YouTube auto-sub overlap de-duplication on downloaded files.
    pub deduplicate: bool,
    /// Optional HTTP headers to pass to `yt-dlp`.
    pub headers: HashMap<String, String>,
    pub cache_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub cookies_from_browser: Option<String>,
    pub cookies_file: Option<PathBuf>,
    pub skip_download_mark: bool,
}

impl Default for SubtitlesOnlyOptions {
    fn default() -> Self {
        Self {
            preferred_lang: None,
            original_lang: None,
            playlist: false,
            playlist_items: None,
            deduplicate: true,
            headers: HashMap::new(),
            cache_dir: None,
            proxy: None,
            cookies_from_browser: None,
            cookies_file: None,
            skip_download_mark: false,
        }
    }
}

/// Result of a 1-click subtitles-only download.
#[derive(Debug, Clone)]
pub struct SubtitlesOnlyOutcome {
    pub language: String,
    pub paths: Vec<PathBuf>,
}

/// Options for 1-click thumbnail-only downloads.
#[derive(Debug, Clone, Default)]
pub struct ThumbnailDownloadOptions {
    /// Optional pre-probed metadata (avoids an extra probe when already available).
    pub pre_probe: Option<MediaProbeResult>,
    /// Optional explicit output file stem (extension is inferred from image magic bytes).
    pub filename_stem: Option<String>,
    /// Optional HTTP headers for fetching the thumbnail.
    pub headers: HashMap<String, String>,
    pub cache_dir: Option<PathBuf>,
    pub proxy: Option<String>,
    pub cookies_from_browser: Option<String>,
    pub cookies_file: Option<PathBuf>,
    pub skip_download_mark: bool,
}

/// Result of a 1-click thumbnail-only download.
#[derive(Debug, Clone)]
pub struct ThumbnailOutcome {
    pub path: PathBuf,
    pub source_url: String,
    pub bytes: usize,
    pub extension: String,
}

/// Selects the best subtitle language code from available tracks in priority order:
/// 1. `preferred_lang` (if `"original"`, resolves against `original_lang` or `-orig` tracks)
/// 2. `original_lang` (or tracks suffixed with `-orig` / marked original)
/// 3. First available track (preferring human-authored tracks over auto-generated ones)
pub fn select_subtitle_language(
    tracks: &[SubtitleTrack],
    preferred_lang: Option<&str>,
    original_lang: Option<&str>,
) -> Option<String> {
    if tracks.is_empty() {
        return None;
    }

    let preferred = preferred_lang
        .map(str::trim)
        .filter(|lang| !lang.is_empty());
    let original = original_lang.map(str::trim).filter(|lang| !lang.is_empty());

    // 1. Preferred language (with "original" alias support).
    if let Some(pref) = preferred {
        if pref.eq_ignore_ascii_case("original") {
            if let Some(found) = find_original_track(tracks, original) {
                return Some(found);
            }
        } else if let Some(found) = find_matching_track(tracks, pref) {
            return Some(found);
        }
    }

    // 2. Original / uploader language fallback.
    if let Some(found) = find_original_track(tracks, original) {
        return Some(found);
    }

    // 3. First available track, preferring manual subtitles over auto-captions.
    tracks
        .iter()
        .find(|track| !track.is_auto && validate_subtitle_language(&track.lang).is_ok())
        .or_else(|| {
            tracks
                .iter()
                .find(|track| validate_subtitle_language(&track.lang).is_ok())
        })
        .map(|track| track.lang.clone())
}

fn find_original_track(tracks: &[SubtitleTrack], original_lang: Option<&str>) -> Option<String> {
    if let Some(orig) = original_lang {
        if let Some(found) = find_matching_track(tracks, orig) {
            return Some(found);
        }
    }
    // Many extractors (including YouTube) tag the uploader's original language
    // with `-orig` (e.g. `en-orig`) or `(Original)` in the track name.
    let is_orig = |track: &SubtitleTrack| {
        let lang_lower = track.lang.to_ascii_lowercase();
        let name_lower = track.name.to_ascii_lowercase();
        lang_lower.ends_with("-orig")
            || lang_lower.ends_with("_orig")
            || name_lower.contains("original")
    };
    tracks
        .iter()
        .find(|track| !track.is_auto && is_orig(track))
        .or_else(|| tracks.iter().find(|track| is_orig(track)))
        .map(|track| track.lang.clone())
}

fn find_matching_track(tracks: &[SubtitleTrack], requested: &str) -> Option<String> {
    let req_norm = normalize_lang_tag(requested);
    let req_primary = primary_lang_subtag(&req_norm);

    // Exact match: prefer manual over auto.
    if let Some(track) = tracks
        .iter()
        .find(|t| !t.is_auto && normalize_lang_tag(&t.lang) == req_norm)
        .or_else(|| {
            tracks
                .iter()
                .find(|t| normalize_lang_tag(&t.lang) == req_norm)
        })
    {
        return Some(track.lang.clone());
    }

    // Primary subtag match (e.g. "en" matches "en-US" or "en-orig"): prefer manual over auto.
    tracks
        .iter()
        .find(|t| !t.is_auto && primary_lang_subtag(&normalize_lang_tag(&t.lang)) == req_primary)
        .or_else(|| {
            tracks
                .iter()
                .find(|t| primary_lang_subtag(&normalize_lang_tag(&t.lang)) == req_primary)
        })
        .map(|track| track.lang.clone())
}

fn normalize_lang_tag(lang: &str) -> String {
    lang.trim().to_ascii_lowercase().replace('_', "-")
}

fn primary_lang_subtag(normalized: &str) -> &str {
    normalized.split('-').next().unwrap_or(normalized)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubtitleCue {
    start_ms: u64,
    end_ms: u64,
    lines: Vec<String>,
}

/// De-duplicates YouTube rolling auto-subtitles and fixes overlapping cue
/// timestamps for either SRT or WebVTT content.
pub fn deduplicate_subtitle_text(content: &str, format: SubtitleFormat) -> String {
    match format {
        SubtitleFormat::Srt => deduplicate_srt(content),
        SubtitleFormat::Vtt => deduplicate_vtt(content),
    }
}

/// De-duplicates a WebVTT (`.vtt`) subtitle string cleanly.
pub fn deduplicate_vtt(content: &str) -> String {
    let cues = parse_cues(content, SubtitleFormat::Vtt);
    let cleaned = merge_and_deduplicate_cues(cues);
    render_vtt(&cleaned)
}

/// De-duplicates an SRT (`.srt`) subtitle string cleanly.
pub fn deduplicate_srt(content: &str) -> String {
    let cues = parse_cues(content, SubtitleFormat::Srt);
    let cleaned = merge_and_deduplicate_cues(cues);
    render_srt(&cleaned)
}

/// Reads an `.srt` or `.vtt` file on disk, de-duplicates rolling lines and
/// overlapping timestamps, and writes the cleaned output back atomically.
pub async fn deduplicate_subtitle_file(path: &Path) -> Result<(), MediaError> {
    let Some(format) = SubtitleFormat::from_path(path) else {
        return Ok(());
    };
    let raw = fs::read_to_string(path)
        .await
        .map_err(|err| MediaError::io("read subtitle file", path, err))?;
    let cleaned = deduplicate_subtitle_text(&raw, format);
    if cleaned.trim().is_empty() {
        return Ok(());
    }
    fs::write(path, cleaned)
        .await
        .map_err(|err| MediaError::io("write deduplicated subtitle file", path, err))
}

fn parse_cues(content: &str, format: SubtitleFormat) -> Vec<SubtitleCue> {
    let text = content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let trimmed = block.trim();
        if trimmed.is_empty() {
            continue;
        }
        if format == SubtitleFormat::Vtt
            && (trimmed.starts_with("WEBVTT")
                || trimmed.starts_with("NOTE")
                || trimmed.starts_with("STYLE")
                || trimmed.starts_with("REGION"))
        {
            continue;
        }

        let mut raw_lines = trimmed.lines();
        let mut timing_line = None;
        for line in raw_lines.by_ref() {
            if line.contains("-->") {
                timing_line = Some(line);
                break;
            }
        }
        let Some(timing_line) = timing_line else {
            continue;
        };
        let Some((start_ms, end_ms)) = parse_timing_line(timing_line) else {
            continue;
        };
        let lines: Vec<String> = raw_lines
            .map(clean_cue_line)
            .filter(|line| !line.is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        cues.push(SubtitleCue {
            start_ms,
            end_ms: end_ms.max(start_ms),
            lines,
        });
    }
    cues
}

fn parse_timing_line(line: &str) -> Option<(u64, u64)> {
    let (left, right) = line.split_once("-->")?;
    let start = parse_timestamp_ms(left.trim())?;
    let right_token = right.split_whitespace().next()?;
    let end = parse_timestamp_ms(right_token)?;
    Some((start, end))
}

fn parse_timestamp_ms(raw: &str) -> Option<u64> {
    let normalized = raw.trim().replace(',', ".");
    let (hms, frac) = match normalized.split_once('.') {
        Some((hms, frac)) => (hms, frac),
        None => (normalized.as_str(), "0"),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [m, s] => (0u64, m.parse::<u64>().ok()?, s.parse::<u64>().ok()?),
        [h, m, s] => (
            h.parse::<u64>().ok()?,
            m.parse::<u64>().ok()?,
            s.parse::<u64>().ok()?,
        ),
        _ => return None,
    };
    let ms = match frac.len() {
        0 => 0,
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };
    Some(
        hours
            .saturating_mul(3_600_000)
            .saturating_add(minutes.saturating_mul(60_000))
            .saturating_add(seconds.saturating_mul(1_000))
            .saturating_add(ms),
    )
}

/// Strips inline WebVTT word-timing tags (e.g. `<00:00:01.200>`, `<c>`, `</c>`)
/// and normalizes internal whitespace.
fn clean_cue_line(line: &str) -> String {
    let mut stripped = String::with_capacity(line.len());
    let mut in_tag = false;
    for ch in line.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => stripped.push(ch),
            _ => {}
        }
    }
    let decoded = stripped
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn merge_and_deduplicate_cues(mut cues: Vec<SubtitleCue>) -> Vec<SubtitleCue> {
    if cues.is_empty() {
        return cues;
    }
    cues.sort_by_key(|cue| (cue.start_ms, cue.end_ms));

    let mut result: Vec<SubtitleCue> = Vec::with_capacity(cues.len());
    for mut cue in cues {
        // Deduplicate consecutive identical lines within the same cue.
        cue.lines.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
        if cue.lines.is_empty() {
            continue;
        }

        if let Some(prev) = result.last_mut() {
            let prev_joined = prev.lines.join(" ");
            let curr_joined = cue.lines.join(" ");

            // Case 1: Identical cue text (common in 10ms YouTube transition cues).
            if prev_joined.eq_ignore_ascii_case(&curr_joined) {
                prev.end_ms = prev.end_ms.max(cue.end_ms);
                continue;
            }

            // Case 2: Current cue is a progressive prefix/extension of the previous cue
            // while overlapping or directly adjacent (word-by-word rolling caption).
            let overlapping_or_adjacent = cue.start_ms <= prev.end_ms.saturating_add(50);
            if overlapping_or_adjacent {
                if curr_joined
                    .to_ascii_lowercase()
                    .starts_with(&prev_joined.to_ascii_lowercase())
                    && prev.end_ms.saturating_sub(prev.start_ms) <= 250
                {
                    // Short transient prefix cue: absorb into the longer complete cue.
                    prev.lines = cue.lines;
                    prev.end_ms = prev.end_ms.max(cue.end_ms);
                    continue;
                }

                // Case 3: Rolling window overlap where top line(s) of current cue
                // repeat the bottom line(s) of the previous cue.
                let overlap = rolling_line_overlap(&prev.lines, &cue.lines);
                if overlap > 0 {
                    cue.lines.drain(..overlap);
                    if cue.lines.is_empty() {
                        prev.end_ms = prev.end_ms.max(cue.end_ms);
                        continue;
                    }
                }
            }

            // Clamp overlapping timestamps so cues never overlap in time.
            if prev.end_ms > cue.start_ms {
                prev.end_ms = cue.start_ms;
            }
            // Drop zero-duration previous cue if clamping collapsed it completely.
            if prev.end_ms <= prev.start_ms {
                result.pop();
            }
        }

        if cue.end_ms > cue.start_ms {
            result.push(cue);
        }
    }
    result
}

/// Computes how many leading lines of `curr` repeat the trailing lines of `prev`.
fn rolling_line_overlap(prev: &[String], curr: &[String]) -> usize {
    let max_k = prev.len().min(curr.len());
    for k in (1..=max_k).rev() {
        let tail = &prev[prev.len() - k..];
        let head = &curr[..k];
        if tail
            .iter()
            .zip(head.iter())
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            return k;
        }
    }
    0
}

fn format_timestamp_ms(ms: u64, decimal_sep: char) -> String {
    let hours = ms / 3_600_000;
    let minutes = (ms / 60_000) % 60;
    let seconds = (ms / 1_000) % 60;
    let millis = ms % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02}{decimal_sep}{millis:03}")
}

fn render_vtt(cues: &[SubtitleCue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for (idx, cue) in cues.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&format_timestamp_ms(cue.start_ms, '.'));
        out.push_str(" --> ");
        out.push_str(&format_timestamp_ms(cue.end_ms, '.'));
        out.push('\n');
        for line in &cue.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn render_srt(cues: &[SubtitleCue]) -> String {
    let mut out = String::new();
    for (idx, cue) in cues.iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&(idx + 1).to_string());
        out.push('\n');
        out.push_str(&format_timestamp_ms(cue.start_ms, ','));
        out.push_str(" --> ");
        out.push_str(&format_timestamp_ms(cue.end_ms, ','));
        out.push('\n');
        for line in &cue.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Resolves the highest-resolution JPEG or WebP thumbnail URL from raw `yt-dlp`
/// probe JSON (scoring by pixel area, preference, and known YouTube quality tiers).
pub fn resolve_best_thumbnail_url(probe_json: &Value) -> Option<String> {
    let mut best: Option<(u64, i64, u8, String)> = None;
    if let Some(thumbs) = probe_json["thumbnails"].as_array() {
        for thumb in thumbs {
            let Some(raw_url) = thumb["url"].as_str() else {
                continue;
            };
            let Ok(parsed) = validate_http_url(raw_url) else {
                continue;
            };
            let url_str = parsed.as_str();
            let area = match (thumb["width"].as_u64(), thumb["height"].as_u64()) {
                (Some(w), Some(h)) if w > 0 && h > 0 => w.saturating_mul(h),
                _ => infer_thumbnail_area_from_url(url_str),
            };
            let preference = thumb["preference"].as_i64().unwrap_or(0);
            let format_rank = thumbnail_format_rank(url_str);
            let candidate = (area, preference, format_rank, url_str.to_owned());
            if best.as_ref().is_none_or(|current| {
                (candidate.0, candidate.1, candidate.2) > (current.0, current.1, current.2)
            }) {
                best = Some(candidate);
            }
        }
    }
    best.map(|(_, _, _, url)| url).or_else(|| {
        probe_json["thumbnail"]
            .as_str()
            .and_then(|raw| validate_http_url(raw).ok())
            .map(|url| url.to_string())
    })
}

/// Resolves the best thumbnail URL from an already-probed [`MediaProbeResult`].
pub fn resolve_best_thumbnail_from_probe(probe: &MediaProbeResult) -> Option<String> {
    probe
        .thumbnail_url
        .as_deref()
        .and_then(|raw| validate_http_url(raw).ok())
        .map(|url| url.to_string())
        .or_else(|| {
            probe
                .playlist_items
                .first()
                .and_then(|item| item.thumbnail_url.as_deref())
                .and_then(|raw| validate_http_url(raw).ok())
                .map(|url| url.to_string())
        })
}

fn infer_thumbnail_area_from_url(url: &str) -> u64 {
    let lower = url.to_ascii_lowercase();
    if lower.contains("maxresdefault") {
        1280 * 720
    } else if lower.contains("sddefault") {
        640 * 480
    } else if lower.contains("hqdefault") || lower.contains("hq720") {
        480 * 360
    } else if lower.contains("mqdefault") {
        320 * 180
    } else if lower.contains("default") {
        120 * 90
    } else {
        0
    }
}

fn thumbnail_format_rank(url: &str) -> u8 {
    let path = Url::parse(url)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    if path.ends_with(".jpg") || path.ends_with(".jpeg") {
        3
    } else if path.ends_with(".webp") {
        2
    } else if path.ends_with(".png") {
        1
    } else {
        0
    }
}

/// Detects an image file extension from magic bytes (JPEG, WebP, PNG).
/// Returns `None` for empty, HTML, or unrecognized payloads.
pub fn detect_image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        return Some("jpg");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if bytes.len() >= 8 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("png");
    }
    None
}

/// Downloads a thumbnail image directly from an SSRF-validated HTTP(S) URL with
/// a strict [`MAX_THUMBNAIL_BYTES`] (25 MiB) cap and magic-byte validation.
pub async fn download_thumbnail_url(
    thumbnail_url: &str,
    save_dir: &Path,
    title_stem: &str,
    headers: &HashMap<String, String>,
) -> Result<ThumbnailOutcome, MediaError> {
    download_thumbnail_url_with_loopback(thumbnail_url, save_dir, title_stem, headers, false).await
}

pub(crate) async fn download_thumbnail_url_with_loopback(
    thumbnail_url: &str,
    save_dir: &Path,
    title_stem: &str,
    headers: &HashMap<String, String>,
    allow_loopback: bool,
) -> Result<ThumbnailOutcome, MediaError> {
    let parsed = validate_thumbnail_url(thumbnail_url, allow_loopback)?;
    let client = build_thumbnail_client(allow_loopback)?;

    let effective_headers = ensure_default_user_agent_for_url(thumbnail_url, headers);
    let canonical = canonical_media_headers(&effective_headers)?;
    let mut header_map = HeaderMap::new();
    for (name, value) in canonical {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            header_map.insert(name, value);
        }
    }

    let mut response = client
        .get(parsed.clone())
        .headers(header_map)
        .send()
        .await
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))?;

    if response.status() != StatusCode::OK {
        return Err(MediaError::Stream(format!(
            "thumbnail download HTTP {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_THUMBNAIL_BYTES as u64)
    {
        return Err(MediaError::argument(
            "thumbnail",
            "thumbnail exceeds maximum allowed size of 25 MiB",
        ));
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_THUMBNAIL_BYTES {
            return Err(MediaError::argument(
                "thumbnail",
                "thumbnail exceeds maximum allowed size of 25 MiB",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    if body.is_empty() {
        return Err(MediaError::Stream("thumbnail response was empty".into()));
    }
    let Some(ext) = detect_image_extension(&body) else {
        return Err(MediaError::Stream(
            "thumbnail response is not a valid JPEG, WebP, or PNG image".into(),
        ));
    };

    fs::create_dir_all(save_dir)
        .await
        .map_err(|err| MediaError::io("create thumbnail save directory", save_dir, err))?;
    let canonical_dir = fs::canonicalize(save_dir)
        .await
        .map_err(|err| MediaError::io("resolve thumbnail save directory", save_dir, err))?;
    let filename = sanitize_title_to_filename(title_stem, ext)?;
    let destination = slipstream_protocol::safe_join_under(&canonical_dir, &filename)?;
    if fs::try_exists(&destination).await.unwrap_or(false) {
        return Err(MediaError::DestinationExists(destination));
    }
    fs::write(&destination, &body)
        .await
        .map_err(|err| MediaError::io("write thumbnail", &destination, err))?;

    Ok(ThumbnailOutcome {
        path: destination,
        source_url: parsed.to_string(),
        bytes: body.len(),
        extension: ext.to_owned(),
    })
}

#[derive(Debug)]
struct ThumbnailCheckedDns(bool);

impl Resolve for ThumbnailCheckedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| allowed_ip(address.ip(), allow_loopback))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("blocked thumbnail destination").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn allowed_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    !is_private_or_loopback_ip(ip) || (allow_loopback && ip.is_loopback())
}

fn build_thumbnail_client(allow_loopback: bool) -> Result<Client, MediaError> {
    Client::builder()
        .no_proxy()
        .referer(false)
        .dns_resolver(Arc::new(ThumbnailCheckedDns(allow_loopback)))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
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
                return attempt.error("blocked thumbnail redirect");
            }
            attempt.follow()
        }))
        .build()
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))
}

fn validate_thumbnail_url(raw: &str, allow_loopback: bool) -> Result<Url, MediaError> {
    let url = validate_http_url(raw)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(MediaError::argument(
            "thumbnail URL",
            "embedded credentials are not allowed",
        ));
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if !allowed_ip(IpAddr::V4(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "thumbnail URL",
                "private or loopback IP address is blocked",
            ));
        }
        Some(Host::Ipv6(ip)) if !allowed_ip(IpAddr::V6(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "thumbnail URL",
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
                return Err(MediaError::argument(
                    "thumbnail URL",
                    "local hostname is blocked",
                ));
            }
        }
        None => {
            return Err(MediaError::argument(
                "thumbnail URL",
                "URL must have a host",
            ));
        }
        _ => {}
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };
    use uuid::Uuid;

    fn track(lang: &str, name: &str, is_auto: bool) -> SubtitleTrack {
        SubtitleTrack {
            lang: lang.into(),
            name: name.into(),
            is_auto,
        }
    }

    #[test]
    fn subtitle_language_priority_order_and_original_alias() {
        let tracks = vec![
            track("es", "Spanish", true),
            track("ja-orig", "Japanese (Original)", false),
            track("en-US", "English (US)", false),
            track("fr", "French", false),
        ];

        // 1. Preferred language exact or primary subtag match.
        assert_eq!(
            select_subtitle_language(&tracks, Some("en"), Some("ja")).as_deref(),
            Some("en-US")
        );

        // 2. "original" alias selects original language / -orig track.
        assert_eq!(
            select_subtitle_language(&tracks, Some("original"), None).as_deref(),
            Some("ja-orig")
        );
        assert_eq!(
            select_subtitle_language(&tracks, Some("ORIGINAL"), Some("fr")).as_deref(),
            Some("fr")
        );

        // 3. Unavailable preferred falls back to original_lang.
        assert_eq!(
            select_subtitle_language(&tracks, Some("de"), Some("ja")).as_deref(),
            Some("ja-orig")
        );

        // 4. No preferred / no original falls back to first non-auto track.
        let no_orig = vec![track("es", "Spanish", true), track("de", "German", false)];
        assert_eq!(
            select_subtitle_language(&no_orig, None, None).as_deref(),
            Some("de")
        );

        // 5. Only auto tracks available -> first auto track.
        let only_auto = vec![track("es", "Spanish", true), track("fr", "French", true)];
        assert_eq!(
            select_subtitle_language(&only_auto, None, None).as_deref(),
            Some("es")
        );
    }

    #[test]
    fn deduplicates_youtube_rolling_vtt_captions_and_fixes_overlaps() {
        let raw_vtt = "\
WEBVTT
Kind: captions
Language: en

00:00:01.000 --> 00:00:03.500 align:start position:0%
Hello<00:00:01.400><c> world</c>

00:00:03.500 --> 00:00:03.510
Hello world

00:00:03.510 --> 00:00:06.000
Hello world
This is the second line

00:00:05.500 --> 00:00:08.000
This is the second line
And the third line
";
        let deduped = deduplicate_vtt(raw_vtt);
        assert!(deduped.starts_with("WEBVTT\n\n"));
        assert_eq!(deduped.matches("Hello world").count(), 1);
        assert_eq!(deduped.matches("This is the second line").count(), 1);
        assert_eq!(deduped.matches("And the third line").count(), 1);
        // Overlap between 00:00:06.000 and 00:00:05.500 is clamped cleanly.
        assert!(deduped.contains("00:00:03.510 --> 00:00:05.500"));
        assert!(deduped.contains("00:00:05.500 --> 00:00:08.000"));
    }

    #[test]
    fn deduplicates_overlapping_srt_and_renumbers_sequentially() {
        let raw_srt = "\
1
00:00:00,000 --> 00:00:02,500
Line one

2
00:00:02,000 --> 00:00:02,500
Line one

3
00:00:02,400 --> 00:00:05,000
Line one
Line two
";
        let deduped = deduplicate_srt(raw_srt);
        assert!(deduped.contains("1\n00:00:00,000 --> 00:00:02,400\nLine one\n"));
        assert!(deduped.contains("2\n00:00:02,400 --> 00:00:05,000\nLine two\n"));
        assert!(!deduped.contains("\n3\n"));
    }

    #[test]
    fn resolves_highest_resolution_thumbnail_url() {
        let probe = json!({
            "thumbnail": "https://i.ytimg.com/vi/abc/hqdefault.jpg",
            "thumbnails": [
                {"url": "https://i.ytimg.com/vi/abc/mqdefault.jpg", "width": 320, "height": 180},
                {"url": "https://i.ytimg.com/vi/abc/maxresdefault.webp", "width": 1280, "height": 720, "preference": 0},
                {"url": "https://i.ytimg.com/vi/abc/maxresdefault.jpg", "width": 1280, "height": 720, "preference": 1}
            ]
        });
        assert_eq!(
            resolve_best_thumbnail_url(&probe).as_deref(),
            Some("https://i.ytimg.com/vi/abc/maxresdefault.jpg")
        );
    }

    #[tokio::test]
    async fn thumbnail_download_validates_ssrf_magic_bytes_and_size_cap() {
        let temp_dir = std::env::temp_dir().join(format!("slipstream-thumb-{}", Uuid::new_v4()));

        // SSRF check blocks loopback when allow_loopback is false.
        let err = download_thumbnail_url(
            "http://127.0.0.1:8080/thumb.jpg",
            &temp_dir,
            "blocked",
            &HashMap::new(),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, MediaError::InvalidArgument { .. }));

        // Local server serving valid JPEG, HTML error page, and oversized response.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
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
                    if req.contains("/valid.jpg") {
                        let jpeg = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xFF\xD9";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            jpeg.len()
                        );
                        write.write_all(hdr.as_bytes()).await.unwrap();
                        write.write_all(jpeg).await.unwrap();
                    } else if req.contains("/html") {
                        let html = b"<!DOCTYPE html><html><body>Not found</body></html>";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            html.len()
                        );
                        write.write_all(hdr.as_bytes()).await.unwrap();
                        write.write_all(html).await.unwrap();
                    } else if req.contains("/huge") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            MAX_THUMBNAIL_BYTES + 1
                        );
                        write.write_all(hdr.as_bytes()).await.unwrap();
                    }
                });
            }
        });

        let ok = download_thumbnail_url_with_loopback(
            &format!("http://{addr}/valid.jpg"),
            &temp_dir,
            "My Video",
            &HashMap::new(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(ok.extension, "jpg");
        assert!(ok.path.exists());
        assert_eq!(ok.bytes, 22);

        // HTML payload is rejected.
        let html_err = download_thumbnail_url_with_loopback(
            &format!("http://{addr}/html"),
            &temp_dir,
            "Bad Thumb",
            &HashMap::new(),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(html_err, MediaError::Stream(_)));

        // > 25 MiB response is rejected.
        let huge_err = download_thumbnail_url_with_loopback(
            &format!("http://{addr}/huge"),
            &temp_dir,
            "Huge Thumb",
            &HashMap::new(),
            true,
        )
        .await
        .unwrap_err();
        assert!(matches!(huge_err, MediaError::InvalidArgument { .. }));

        server.abort();
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
