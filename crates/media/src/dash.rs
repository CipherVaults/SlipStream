//! Native pure-Rust MPEG-DASH (`.mpd`) manifest parser and fast prober.
//!
//! Parses size-bounded (`<= 4 MiB`), XXE-free MPEG-DASH XML manifests with
//! SSRF-safe URL resolution into SlipStream's [`MediaProbeResult`] format list,
//! allowing `.mpd` links to probe rapidly in Rust before falling back to `yt-dlp`.

use std::{
    collections::{HashMap, HashSet},
    io,
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header::{HeaderMap, HeaderName, HeaderValue},
    Client, StatusCode,
};
use serde::{Deserialize, Serialize};
use slipstream_protocol::{
    is_private_or_loopback_ip, validate_http_url, MediaAudioTrack, MediaFormatOption,
    MediaProbeResult, SubtitleTrack,
};
use url::{Host, Url};

use crate::{
    args::{canonical_media_headers, ensure_default_user_agent_for_url, validate_format_id},
    MediaError, ProbeOptions,
};

/// Maximum accepted DASH `.mpd` manifest size (4 MiB).
pub const MAX_DASH_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_XML_DEPTH: usize = 64;
const MAX_XML_ELEMENTS: usize = 16_384;
const MAX_FORMATS: usize = 64;
const MAX_SUBTITLES: usize = 64;

/// Parsed `SegmentTemplate` attributes from a DASH manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashSegmentTemplate {
    pub media: Option<String>,
    pub initialization: Option<String>,
    pub timescale: Option<u64>,
    pub duration: Option<u64>,
    pub start_number: Option<u64>,
}

/// Parsed `SegmentList` attributes and segment URLs from a DASH manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DashSegmentList {
    pub timescale: Option<u64>,
    pub duration: Option<u64>,
    pub initialization_url: Option<String>,
    pub segment_urls: Vec<String>,
}

/// A single resolved MPEG-DASH `Representation` with inherited attributes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashRepresentation {
    pub id: String,
    pub period_id: Option<String>,
    pub adaptation_set_id: Option<String>,
    pub content_type: Option<String>,
    pub mime_type: Option<String>,
    pub codecs: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bandwidth: Option<u64>,
    pub frame_rate: Option<f32>,
    pub lang: Option<String>,
    pub base_url: Option<String>,
    pub segment_template: Option<DashSegmentTemplate>,
    pub segment_list: Option<DashSegmentList>,
}

/// Parsed MPEG-DASH `.mpd` manifest.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DashManifest {
    pub manifest_type: Option<String>,
    pub duration_seconds: Option<u64>,
    pub base_url: Option<String>,
    pub representations: Vec<DashRepresentation>,
}

/// Returns `true` if `url` is a valid HTTP(S) URL whose path ends with `.mpd`
/// (case-insensitive).
pub fn is_dash_manifest_url(url: &str) -> bool {
    let Ok(parsed) = validate_http_url(url) else {
        return false;
    };
    parsed
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .is_some_and(|segment| {
            segment.len() > 4 && segment[segment.len() - 4..].eq_ignore_ascii_case(".mpd")
        })
}

/// Parses a size-bounded (`<= 4 MiB`), XXE-safe MPEG-DASH `.mpd` XML document
/// and validates all resolved URLs against SSRF/private-IP rules.
pub fn parse_dash_manifest(xml: &[u8], base_url: &str) -> Result<DashManifest, MediaError> {
    parse_dash_manifest_with_loopback(xml, base_url, false)
}

struct ParsedDashManifest {
    manifest: DashManifest,
    requires_ytdlp_format_alignment: bool,
}

pub(crate) fn parse_dash_manifest_with_loopback(
    xml: &[u8],
    base_url: &str,
    allow_loopback: bool,
) -> Result<DashManifest, MediaError> {
    parse_dash_manifest_internal(xml, base_url, allow_loopback).map(|parsed| parsed.manifest)
}

fn parse_dash_manifest_internal(
    xml: &[u8],
    base_url: &str,
    allow_loopback: bool,
) -> Result<ParsedDashManifest, MediaError> {
    if xml.is_empty() {
        return Err(MediaError::argument("DASH manifest", "manifest is empty"));
    }
    if xml.len() > MAX_DASH_MANIFEST_BYTES {
        return Err(MediaError::argument(
            "DASH manifest",
            "manifest exceeds maximum allowed size of 4 MiB",
        ));
    }
    if xml.contains(&0) {
        return Err(MediaError::argument(
            "DASH manifest",
            "manifest contains NUL bytes",
        ));
    }

    let base = validate_dash_url(base_url, allow_loopback)?;
    let text = std::str::from_utf8(xml)
        .map_err(|_| MediaError::argument("DASH manifest", "manifest is not valid UTF-8"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    // Defense-in-depth: reject any DTD / entity declaration before parsing.
    let upper = text.to_ascii_uppercase();
    if upper.contains("<!DOCTYPE") || upper.contains("<!ENTITY") {
        return Err(MediaError::argument(
            "DASH manifest",
            "DOCTYPE and ENTITY declarations are forbidden",
        ));
    }

    let root = XmlParser::new(text).parse_document()?;
    if !root.name.eq_ignore_ascii_case("MPD") {
        return Err(MediaError::argument(
            "DASH manifest",
            "root XML element must be <MPD>",
        ));
    }
    reject_dash_drm(&root)?;

    let manifest_type = root.attr("type").map(str::to_owned);
    let mpd_duration = root
        .attr("mediaPresentationDuration")
        .and_then(parse_iso8601_duration);
    let mpd_base = resolve_child_base_url(&root, &base, allow_loopback)?;
    let effective_mpd_base = mpd_base.as_ref().unwrap_or(&base);

    let mut representations = Vec::new();
    let mut period_duration_sum: u64 = 0;
    let mut any_period_duration = false;
    let mut rep_ordinal: usize = 0;
    let mut requires_ytdlp_format_alignment = false;
    let mut seen_playable_ids = HashSet::new();

    for period in root.children_named("Period") {
        let period_id = period.attr("id").map(str::to_owned);
        if let Some(dur) = period.attr("duration").and_then(parse_iso8601_duration) {
            period_duration_sum = period_duration_sum.saturating_add(dur);
            any_period_duration = true;
        }
        let period_base = resolve_child_base_url(period, effective_mpd_base, allow_loopback)?;
        let effective_period_base = period_base.as_ref().unwrap_or(effective_mpd_base);

        for adaptation in period.children_named("AdaptationSet") {
            if is_trickplay_adaptation_set(adaptation) {
                continue;
            }
            let adaptation_id = adaptation.attr("id").map(str::to_owned);
            let adaptation_content_type = adaptation.attr("contentType").map(str::to_owned);
            let adaptation_mime = adaptation.attr("mimeType").map(str::to_owned);
            let adaptation_codecs = adaptation.attr("codecs").map(str::to_owned);
            let adaptation_width = adaptation.attr("width").and_then(|v| v.parse::<u32>().ok());
            let adaptation_height = adaptation
                .attr("height")
                .and_then(|v| v.parse::<u32>().ok());
            let adaptation_fps = adaptation.attr("frameRate").and_then(parse_frame_rate);
            let adaptation_lang = adaptation.attr("lang").map(str::to_owned);
            let adaptation_base =
                resolve_child_base_url(adaptation, effective_period_base, allow_loopback)?;
            let effective_adaptation_base =
                adaptation_base.as_ref().unwrap_or(effective_period_base);

            let adaptation_template = adaptation
                .child_named("SegmentTemplate")
                .map(|el| parse_segment_template(el, effective_adaptation_base, allow_loopback))
                .transpose()?;
            let adaptation_list = adaptation
                .child_named("SegmentList")
                .map(|el| parse_segment_list(el, effective_adaptation_base, allow_loopback))
                .transpose()?;

            for rep in adaptation.children_named("Representation") {
                rep_ordinal += 1;
                let raw_id = rep.attr("id").map(str::trim).filter(|id| !id.is_empty());
                let id = raw_id
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("dash-{rep_ordinal}"));
                let rep_base =
                    resolve_child_base_url(rep, effective_adaptation_base, allow_loopback)?;
                let effective_rep_base = rep_base.as_ref().unwrap_or(effective_adaptation_base);

                let rep_template = rep
                    .child_named("SegmentTemplate")
                    .map(|el| parse_segment_template(el, effective_rep_base, allow_loopback))
                    .transpose()?;
                let merged_template =
                    merge_segment_templates(adaptation_template.as_ref(), rep_template.as_ref());

                let rep_list = rep
                    .child_named("SegmentList")
                    .map(|el| parse_segment_list(el, effective_rep_base, allow_loopback))
                    .transpose()?;
                let effective_list = rep_list.or_else(|| adaptation_list.clone());

                let mime_type = rep
                    .attr("mimeType")
                    .map(str::to_owned)
                    .or_else(|| adaptation_mime.clone());
                let codecs = rep
                    .attr("codecs")
                    .map(str::to_owned)
                    .or_else(|| adaptation_codecs.clone());
                let width = rep
                    .attr("width")
                    .and_then(|v| v.parse::<u32>().ok())
                    .or(adaptation_width);
                let height = rep
                    .attr("height")
                    .and_then(|v| v.parse::<u32>().ok())
                    .or(adaptation_height);
                let bandwidth = rep.attr("bandwidth").and_then(|v| v.parse::<u64>().ok());
                let frame_rate = rep
                    .attr("frameRate")
                    .and_then(parse_frame_rate)
                    .or(adaptation_fps);

                let representation = DashRepresentation {
                    id,
                    period_id: period_id.clone(),
                    adaptation_set_id: adaptation_id.clone(),
                    content_type: adaptation_content_type.clone(),
                    mime_type,
                    codecs,
                    width,
                    height,
                    bandwidth,
                    frame_rate,
                    lang: adaptation_lang.clone(),
                    base_url: Some(effective_rep_base.as_str().to_owned()),
                    segment_template: merged_template,
                    segment_list: effective_list,
                };
                if !matches!(classify_representation(&representation), RepKind::Subtitle) {
                    let aligned = raw_id.is_some_and(is_ytdlp_aligned_dash_id);
                    if !aligned || !seen_playable_ids.insert(representation.id.clone()) {
                        requires_ytdlp_format_alignment = true;
                    }
                }
                representations.push(representation);
            }
        }
    }

    let duration_seconds = mpd_duration.or(any_period_duration.then_some(period_duration_sum));

    Ok(ParsedDashManifest {
        manifest: DashManifest {
            manifest_type,
            duration_seconds,
            base_url: Some(effective_mpd_base.as_str().to_owned()),
            representations,
        },
        requires_ytdlp_format_alignment,
    })
}

/// Converts a parsed [`DashManifest`] into SlipStream's [`MediaProbeResult`].
pub fn dash_manifest_to_probe(manifest: &DashManifest, source_url: &str) -> MediaProbeResult {
    let mut formats = Vec::new();
    let mut audio_tracks = Vec::new();
    let mut subtitles = Vec::new();
    let mut seen_format_ids = HashSet::new();
    let mut seen_audio_langs = HashSet::new();
    let mut seen_sub_langs = HashSet::new();

    for (index, rep) in manifest.representations.iter().enumerate() {
        let kind = classify_representation(rep);
        match kind {
            RepKind::Subtitle => {
                if subtitles.len() >= MAX_SUBTITLES {
                    continue;
                }
                let lang = rep
                    .lang
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("und");
                if seen_sub_langs.insert(lang.to_ascii_lowercase()) {
                    subtitles.push(SubtitleTrack {
                        lang: lang.to_owned(),
                        name: lang.to_owned(),
                        is_auto: false,
                    });
                }
            }
            RepKind::Video | RepKind::Audio | RepKind::Muxed => {
                if formats.len() >= MAX_FORMATS {
                    continue;
                }
                let raw_id = sanitize_dash_format_id(&rep.id, index + 1);
                let format_id = if seen_format_ids.insert(raw_id.clone()) {
                    raw_id
                } else {
                    let dedup = format!("{raw_id}-{}", index + 1);
                    seen_format_ids.insert(dedup.clone());
                    dedup
                };

                let container = container_from_mime(rep.mime_type.as_deref(), kind);
                let has_video = matches!(kind, RepKind::Video | RepKind::Muxed);
                let has_audio = matches!(kind, RepKind::Audio | RepKind::Muxed);
                let is_audio_only = matches!(kind, RepKind::Audio);

                let (video_codec, audio_codec) = split_codecs(rep.codecs.as_deref(), kind);
                let bitrate_kbps = rep.bandwidth.map(|bps| (bps as f64) / 1000.0);
                let filesize_bytes = match (manifest.duration_seconds, rep.bandwidth) {
                    (Some(secs), Some(bps)) if secs > 0 && bps > 0 => {
                        Some((bps / 8).saturating_mul(secs))
                    }
                    _ => None,
                };

                let label = format_dash_label(
                    rep.height,
                    rep.frame_rate,
                    &container,
                    bitrate_kbps,
                    is_audio_only,
                    rep.lang.as_deref(),
                );

                if is_audio_only {
                    if let Some(lang) = rep.lang.as_deref().map(str::trim).filter(|l| !l.is_empty())
                    {
                        if seen_audio_langs.insert(lang.to_ascii_lowercase()) {
                            audio_tracks.push(MediaAudioTrack {
                                language: lang.to_owned(),
                                format_id: format_id.clone(),
                                kind: None,
                            });
                        }
                    }
                }

                formats.push(MediaFormatOption {
                    format_id,
                    label,
                    container,
                    video_codec,
                    audio_codec,
                    height: rep.height,
                    fps: rep.frame_rate,
                    filesize_bytes,
                    bitrate_kbps,
                    audio_track_kind: None,
                    is_audio_only,
                    has_video,
                    has_audio,
                });
            }
        }
    }

    // Sort video/muxed formats highest resolution and bitrate first, followed by audio-only.
    formats.sort_by(|a, b| {
        a.is_audio_only
            .cmp(&b.is_audio_only)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| {
                b.bitrate_kbps
                    .unwrap_or(0.0)
                    .total_cmp(&a.bitrate_kbps.unwrap_or(0.0))
            })
            .then_with(|| a.format_id.cmp(&b.format_id))
    });

    MediaProbeResult {
        has_direct_http_formats: false,
        title: title_from_dash_url(source_url),
        source_url: source_url.to_owned(),
        extractor: "dash-native".into(),
        duration_seconds: manifest.duration_seconds,
        thumbnail_url: None,
        is_playlist: false,
        playlist_count: None,
        playlist_entries: Vec::new(),
        playlist_items: Vec::new(),
        formats,
        subtitles,
        audio_tracks,
        runtime_diagnostic: None,
    }
}

/// Fetches and parses a remote MPEG-DASH `.mpd` manifest using SSRF-safe HTTP
/// guards and returns a [`MediaProbeResult`].
pub async fn probe_dash_url(
    url: &str,
    options: &ProbeOptions,
) -> Result<MediaProbeResult, MediaError> {
    probe_dash_url_with_loopback(url, options, false).await
}

pub(crate) async fn probe_dash_url_with_loopback(
    url: &str,
    options: &ProbeOptions,
    allow_loopback: bool,
) -> Result<MediaProbeResult, MediaError> {
    let parsed = validate_dash_url(url, allow_loopback)?;
    let client = build_dash_client(allow_loopback)?;

    let effective_headers = ensure_default_user_agent_for_url(url, &options.headers);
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
            "DASH manifest HTTP {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_DASH_MANIFEST_BYTES as u64)
    {
        return Err(MediaError::argument(
            "DASH manifest",
            "manifest exceeds maximum allowed size of 4 MiB",
        ));
    }

    let final_url = response.url().as_str().to_owned();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))?
    {
        if body.len().saturating_add(chunk.len()) > MAX_DASH_MANIFEST_BYTES {
            return Err(MediaError::argument(
                "DASH manifest",
                "manifest exceeds maximum allowed size of 4 MiB",
            ));
        }
        body.extend_from_slice(&chunk);
    }

    let parsed = parse_dash_manifest_internal(&body, &final_url, allow_loopback)?;
    if parsed.requires_ytdlp_format_alignment {
        return Err(MediaError::argument(
            "DASH format IDs",
            "representation IDs require yt-dlp probe alignment",
        ));
    }
    Ok(dash_manifest_to_probe(&parsed.manifest, url))
}

#[derive(Debug)]
struct DashCheckedDns(bool);

impl Resolve for DashCheckedDns {
    fn resolve(&self, name: Name) -> Resolving {
        let allow_loopback = self.0;
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| allowed_ip(address.ip(), allow_loopback))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("blocked DASH manifest destination").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn allowed_ip(ip: IpAddr, allow_loopback: bool) -> bool {
    !is_private_or_loopback_ip(ip) || (allow_loopback && ip.is_loopback())
}

fn build_dash_client(allow_loopback: bool) -> Result<Client, MediaError> {
    Client::builder()
        .no_proxy()
        .referer(false)
        .dns_resolver(Arc::new(DashCheckedDns(allow_loopback)))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(15))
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
                return attempt.error("blocked DASH manifest redirect");
            }
            attempt.follow()
        }))
        .build()
        .map_err(|err| MediaError::Stream(err.without_url().to_string()))
}

fn validate_dash_url(raw: &str, allow_loopback: bool) -> Result<Url, MediaError> {
    let url = validate_http_url(raw)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(MediaError::argument(
            "DASH URL",
            "embedded credentials are not allowed",
        ));
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if !allowed_ip(IpAddr::V4(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "DASH URL",
                "private or loopback IP address is blocked",
            ));
        }
        Some(Host::Ipv6(ip)) if !allowed_ip(IpAddr::V6(ip), allow_loopback) => {
            return Err(MediaError::argument(
                "DASH URL",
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
                    "DASH URL",
                    "local hostname is blocked",
                ));
            }
        }
        None => {
            return Err(MediaError::argument("DASH URL", "URL must have a host"));
        }
        _ => {}
    }
    Ok(url)
}

fn reject_dash_drm(element: &XmlElement) -> Result<(), MediaError> {
    if element.name.eq_ignore_ascii_case("AdaptationSet") && is_trickplay_adaptation_set(element) {
        return Ok(());
    }
    if element.name.eq_ignore_ascii_case("ContentProtection") && is_drm_content_protection(element)
    {
        let scheme = element
            .attr_ignore_ascii_case("schemeIdUri")
            .unwrap_or("unknown");
        return Err(MediaError::drm_protected(&format!(
            "DASH ContentProtection scheme={scheme}"
        )));
    }
    for child in &element.children {
        reject_dash_drm(child)?;
    }
    Ok(())
}

fn is_drm_content_protection(el: &XmlElement) -> bool {
    let scheme = el
        .attr_ignore_ascii_case("schemeIdUri")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let value = el
        .attr_ignore_ascii_case("value")
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let has_kid = el.attr_ignore_ascii_case("default_KID").is_some();
    let has_drm_child = el.children.iter().any(|child| {
        child.name.eq_ignore_ascii_case("pssh")
            || child.name.eq_ignore_ascii_case("pro")
            || child.name.eq_ignore_ascii_case("laurl")
    });

    let explicit_clear_value = matches!(value.as_str(), "none" | "clear" | "unencrypted");
    if explicit_clear_value && !has_kid && !has_drm_child && !scheme.starts_with("urn:uuid:") {
        return false;
    }

    const KNOWN_DRM_MARKERS: &[&str] = &[
        "urn:mpeg:dash:mp4protection:2011",
        "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed", // Widevine
        "9a04f079-9840-4286-ab92-e65be0885f95", // PlayReady
        "94ce86fb-07ff-4f43-adb8-93d2fa968ca2", // FairPlay
        "29701fe4-3cc7-4a34-8c5b-ae90c7439a47", // FairPlay variant
        "e2719d58-a985-b3c9-781a-b030af78d30e", // ClearKey
        "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b", // Common PSSH / ClearKey
        "5e629af5-38da-4063-8977-97ffbd9902d4", // Marlin
        "f239e769-efa3-4850-9c16-a903c6932efb", // Adobe Primetime
        "urn:uuid:",
        "widevine",
        "playready",
        "fairplay",
        "clearkey",
        "marlin",
        "primetime",
        "mp4protection",
        "ca_descriptor",
        "casystemid",
        "urn:mpeg:dash:sea:2012",
        "drm",
        "encryption",
        "protection",
    ];
    if has_kid
        || has_drm_child
        || KNOWN_DRM_MARKERS
            .iter()
            .any(|marker| scheme.contains(marker))
    {
        return true;
    }

    let has_encrypted_value = matches!(
        value.as_str(),
        "cenc" | "cbcs" | "cbc1" | "cens" | "aes" | "aes-128" | "sample-aes" | "drm"
    );
    has_encrypted_value || !scheme.is_empty()
}

fn is_ytdlp_aligned_dash_id(raw: &str) -> bool {
    !raw.is_empty() && !raw.contains(['+', '/', ':']) && validate_format_id(raw).is_ok()
}

fn is_trickplay_adaptation_set(adaptation: &XmlElement) -> bool {
    if adaptation.attr("maxPlayoutRate").is_some() {
        return true;
    }
    for prop_name in ["EssentialProperty", "SupplementalProperty"] {
        for prop in adaptation.children_named(prop_name) {
            if prop
                .attr("schemeIdUri")
                .is_some_and(|uri| uri.to_ascii_lowercase().contains("trickmode"))
            {
                return true;
            }
        }
    }
    for role in adaptation.children_named("Role") {
        if role.attr("value").is_some_and(|val| {
            let lower = val.to_ascii_lowercase();
            lower == "trick" || lower == "trickmode"
        }) {
            return true;
        }
    }
    false
}

/// Downloads a parsed [`DashRepresentation`] whose segments are listed via
/// `SegmentList` using the resilient segmented downloader (bounded 404/410
/// fault budget, 0-byte/HTML retry, progress-bounded URL refresh, and final
/// container validation).
pub async fn download_dash_representation<Refresh, RefreshFut>(
    representation: &DashRepresentation,
    output_path: &std::path::Path,
    headers: &HashMap<String, String>,
    mut refresh_segments: Refresh,
) -> Result<crate::hls::SegmentedDownloadReport, MediaError>
where
    Refresh: FnMut(usize) -> RefreshFut,
    RefreshFut: std::future::Future<Output = Result<Option<Vec<String>>, MediaError>>,
{
    download_dash_representation_with_loopback(
        representation,
        output_path,
        headers,
        &mut refresh_segments,
        false,
    )
    .await
}

pub(crate) async fn download_dash_representation_with_loopback<Refresh, RefreshFut>(
    representation: &DashRepresentation,
    output_path: &std::path::Path,
    headers: &HashMap<String, String>,
    refresh_segments: &mut Refresh,
    allow_loopback: bool,
) -> Result<crate::hls::SegmentedDownloadReport, MediaError>
where
    Refresh: FnMut(usize) -> RefreshFut,
    RefreshFut: std::future::Future<Output = Result<Option<Vec<String>>, MediaError>>,
{
    let Some(list) = representation.segment_list.as_ref() else {
        return Err(MediaError::argument(
            "DASH representation",
            "representation does not contain a SegmentList",
        ));
    };
    let mut urls = list.segment_urls.clone();
    crate::hls::download_segments_resilient_with_loopback(
        list.initialization_url.clone(),
        &mut urls,
        output_path,
        headers,
        refresh_segments,
        allow_loopback,
    )
    .await
}

fn resolve_child_base_url(
    element: &XmlElement,
    parent_base: &Url,
    allow_loopback: bool,
) -> Result<Option<Url>, MediaError> {
    let Some(base_el) = element.child_named("BaseURL") else {
        return Ok(None);
    };
    let raw = base_el.text.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let resolved = parent_base
        .join(raw)
        .map_err(|_| MediaError::argument("DASH BaseURL", "invalid relative or absolute URL"))?;
    let validated = validate_dash_url(resolved.as_str(), allow_loopback)?;
    Ok(Some(validated))
}

fn validate_optional_template_url(
    raw: Option<&str>,
    base: &Url,
    allow_loopback: bool,
) -> Result<Option<String>, MediaError> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    // Only validate scheme/host if it is an absolute URL (or scheme-relative);
    // relative templates often contain DASH `$Number$` / `$Time$` tokens.
    if raw.contains("://") || raw.starts_with("//") {
        let joined = base
            .join(raw)
            .map_err(|_| MediaError::argument("DASH segment URL", "invalid URL"))?;
        validate_dash_url(joined.as_str(), allow_loopback)?;
    }
    Ok(Some(raw.to_owned()))
}

fn parse_segment_template(
    element: &XmlElement,
    base: &Url,
    allow_loopback: bool,
) -> Result<DashSegmentTemplate, MediaError> {
    Ok(DashSegmentTemplate {
        media: validate_optional_template_url(element.attr("media"), base, allow_loopback)?,
        initialization: validate_optional_template_url(
            element.attr("initialization"),
            base,
            allow_loopback,
        )?,
        timescale: element.attr("timescale").and_then(|v| v.parse().ok()),
        duration: element.attr("duration").and_then(|v| v.parse().ok()),
        start_number: element.attr("startNumber").and_then(|v| v.parse().ok()),
    })
}

fn merge_segment_templates(
    parent: Option<&DashSegmentTemplate>,
    child: Option<&DashSegmentTemplate>,
) -> Option<DashSegmentTemplate> {
    match (parent, child) {
        (None, None) => None,
        (Some(p), None) => Some(p.clone()),
        (None, Some(c)) => Some(c.clone()),
        (Some(p), Some(c)) => Some(DashSegmentTemplate {
            media: c.media.clone().or_else(|| p.media.clone()),
            initialization: c
                .initialization
                .clone()
                .or_else(|| p.initialization.clone()),
            timescale: c.timescale.or(p.timescale),
            duration: c.duration.or(p.duration),
            start_number: c.start_number.or(p.start_number),
        }),
    }
}

fn parse_segment_list(
    element: &XmlElement,
    base: &Url,
    allow_loopback: bool,
) -> Result<DashSegmentList, MediaError> {
    let initialization_url = element
        .child_named("Initialization")
        .and_then(|init| init.attr("sourceURL"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let joined = base
                .join(raw)
                .map_err(|_| MediaError::argument("DASH Initialization", "invalid URL"))?;
            let validated = validate_dash_url(joined.as_str(), allow_loopback)?;
            Ok::<_, MediaError>(validated.to_string())
        })
        .transpose()?;

    let mut segment_urls = Vec::new();
    for seg in element.children_named("SegmentURL") {
        if let Some(media) = seg.attr("media").map(str::trim).filter(|s| !s.is_empty()) {
            let joined = base
                .join(media)
                .map_err(|_| MediaError::argument("DASH SegmentURL", "invalid URL"))?;
            let validated = validate_dash_url(joined.as_str(), allow_loopback)?;
            segment_urls.push(validated.to_string());
        }
    }

    Ok(DashSegmentList {
        timescale: element.attr("timescale").and_then(|v| v.parse().ok()),
        duration: element.attr("duration").and_then(|v| v.parse().ok()),
        initialization_url,
        segment_urls,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepKind {
    Video,
    Audio,
    Muxed,
    Subtitle,
}

fn classify_representation(rep: &DashRepresentation) -> RepKind {
    let content = rep
        .content_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mime = rep
        .mime_type
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if content == "text"
        || content == "subtitle"
        || mime.starts_with("text/")
        || mime.contains("ttml")
        || mime.contains("vtt")
    {
        return RepKind::Subtitle;
    }
    if content == "audio" || mime.starts_with("audio/") {
        return RepKind::Audio;
    }
    if content == "video" || mime.starts_with("video/") || rep.height.is_some() {
        if let Some(codecs) = rep.codecs.as_deref() {
            if codecs.contains(',') && has_audio_codec_token(codecs) {
                return RepKind::Muxed;
            }
        }
        return RepKind::Video;
    }
    RepKind::Video
}

fn has_audio_codec_token(codecs: &str) -> bool {
    codecs.split(',').any(|token| {
        let lower = token.trim().to_ascii_lowercase();
        lower.starts_with("mp4a")
            || lower.starts_with("opus")
            || lower.starts_with("vorbis")
            || lower.starts_with("ec-3")
            || lower.starts_with("ac-3")
            || lower.starts_with("flac")
    })
}

fn split_codecs(codecs: Option<&str>, kind: RepKind) -> (Option<String>, Option<String>) {
    let Some(codecs) = codecs.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    match kind {
        RepKind::Video => (Some(codecs.to_owned()), None),
        RepKind::Audio => (None, Some(codecs.to_owned())),
        RepKind::Muxed => {
            let mut video = None;
            let mut audio = None;
            for part in codecs.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if has_audio_codec_token(part) {
                    audio.get_or_insert_with(|| part.to_owned());
                } else {
                    video.get_or_insert_with(|| part.to_owned());
                }
            }
            (video, audio)
        }
        RepKind::Subtitle => (None, None),
    }
}

fn container_from_mime(mime: Option<&str>, kind: RepKind) -> String {
    let mime = mime.unwrap_or_default().to_ascii_lowercase();
    if mime.contains("webm") {
        "webm".into()
    } else if mime.contains("mp4") {
        if matches!(kind, RepKind::Audio) {
            "m4a".into()
        } else {
            "mp4".into()
        }
    } else if mime.contains("mp2t") {
        "ts".into()
    } else if mime.contains("ogg") {
        "ogg".into()
    } else if matches!(kind, RepKind::Audio) {
        "m4a".into()
    } else {
        "mp4".into()
    }
}

fn sanitize_dash_format_id(raw: &str, ordinal: usize) -> String {
    if validate_format_id(raw).is_ok() && !raw.contains(['+', '/']) {
        return raw.to_owned();
    }
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if validate_format_id(&cleaned).is_ok() {
        cleaned
    } else {
        format!("dash-{ordinal}")
    }
}

fn format_dash_label(
    height: Option<u32>,
    fps: Option<f32>,
    container: &str,
    bitrate_kbps: Option<f64>,
    is_audio_only: bool,
    lang: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if is_audio_only {
        parts.push("Audio".to_owned());
        if let Some(lang) = lang.map(str::trim).filter(|s| !s.is_empty()) {
            parts.push(lang.to_owned());
        }
    } else if let Some(h) = height {
        if let Some(f) = fps.filter(|&f| f > 30.5) {
            parts.push(format!("{h}p{}", f.round() as u32));
        } else {
            parts.push(format!("{h}p"));
        }
    } else {
        parts.push("Video".to_owned());
    }
    parts.push(container.to_ascii_uppercase());
    if let Some(kbps) = bitrate_kbps.filter(|&k| k >= 1.0) {
        parts.push(format!("{} kbps", kbps.round() as u64));
    }
    parts.join(" · ")
}

fn title_from_dash_url(source_url: &str) -> String {
    Url::parse(source_url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut s| s.next_back())
                .map(str::to_owned)
        })
        .map(|segment| {
            let trimmed = segment
                .strip_suffix(".mpd")
                .or_else(|| segment.strip_suffix(".MPD"))
                .unwrap_or(&segment);
            trimmed.replace(['_', '-'], " ").trim().to_owned()
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "DASH Stream".into())
}

/// Parses an ISO 8601 duration string such as `PT1H2M3.5S` into whole seconds.
pub(crate) fn parse_iso8601_duration(raw: &str) -> Option<u64> {
    let s = raw.trim();
    let rest = s.strip_prefix('P')?;
    let (date_part, time_part) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut total: f64 = 0.0;
    let mut matched = false;

    if !date_part.is_empty() {
        let mut num = String::new();
        for ch in date_part.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                num.push(ch);
            } else {
                let val: f64 = num.parse().ok()?;
                num.clear();
                matched = true;
                match ch {
                    'D' => total += val * 86_400.0,
                    'W' => total += val * 7.0 * 86_400.0,
                    'M' => total += val * 30.0 * 86_400.0,
                    'Y' => total += val * 365.0 * 86_400.0,
                    _ => return None,
                }
            }
        }
        if !num.is_empty() {
            return None;
        }
    }

    if let Some(time_part) = time_part {
        let mut num = String::new();
        for ch in time_part.chars() {
            if ch.is_ascii_digit() || ch == '.' {
                num.push(ch);
            } else {
                let val: f64 = num.parse().ok()?;
                num.clear();
                matched = true;
                match ch {
                    'H' => total += val * 3_600.0,
                    'M' => total += val * 60.0,
                    'S' => total += val,
                    _ => return None,
                }
            }
        }
        if !num.is_empty() {
            return None;
        }
    }

    if !matched || !total.is_finite() || total < 0.0 {
        return None;
    }
    Some(total.round() as u64)
}

fn parse_frame_rate(raw: &str) -> Option<f32> {
    let trimmed = raw.trim();
    if let Some((num, den)) = trimmed.split_once('/') {
        let n: f32 = num.trim().parse().ok()?;
        let d: f32 = den.trim().parse().ok()?;
        if d > 0.0 && n.is_finite() && d.is_finite() && n > 0.0 {
            return Some(n / d);
        }
        return None;
    }
    let val: f32 = trimmed.parse().ok()?;
    (val.is_finite() && val > 0.0).then_some(val)
}

// ---------------------------------------------------------------------------
// Minimal, bounded, XXE-free pure-Rust XML DOM parser for MPEG-DASH manifests
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct XmlElement {
    name: String,
    attrs: HashMap<String, String>,
    children: Vec<XmlElement>,
    text: String,
}

impl XmlElement {
    fn attr(&self, key: &str) -> Option<&str> {
        self.attrs.get(key).map(String::as_str)
    }

    fn attr_ignore_ascii_case(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value.as_str())
    }

    fn child_named<'a>(&'a self, local_name: &str) -> Option<&'a XmlElement> {
        self.children
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(local_name))
    }

    fn children_named<'a>(&'a self, local_name: &'a str) -> impl Iterator<Item = &'a XmlElement> {
        self.children
            .iter()
            .filter(move |c| c.name.eq_ignore_ascii_case(local_name))
    }
}

struct XmlParser<'a> {
    src: &'a str,
    pos: usize,
    element_count: usize,
}

impl<'a> XmlParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            element_count: 0,
        }
    }

    fn rest(&self) -> &'a str {
        &self.src[self.pos..]
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.rest().as_bytes().first() {
            if b.is_ascii_whitespace() {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn parse_document(&mut self) -> Result<XmlElement, MediaError> {
        self.skip_misc()?;
        let root = self.parse_element(0)?;
        self.skip_misc()?;
        if !self.rest().is_empty() {
            return Err(MediaError::argument(
                "DASH manifest",
                "unexpected trailing content after root element",
            ));
        }
        Ok(root)
    }

    fn skip_misc(&mut self) -> Result<(), MediaError> {
        loop {
            self.skip_ws();
            if self.rest().starts_with("<!--") {
                self.skip_comment()?;
            } else if self.rest().starts_with("<?") {
                self.skip_pi()?;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn skip_comment(&mut self) -> Result<(), MediaError> {
        self.pos += 4;
        let Some(end) = self.rest().find("-->") else {
            return Err(MediaError::argument(
                "DASH manifest",
                "unterminated XML comment",
            ));
        };
        self.pos += end + 3;
        Ok(())
    }

    fn skip_pi(&mut self) -> Result<(), MediaError> {
        self.pos += 2;
        let Some(end) = self.rest().find("?>") else {
            return Err(MediaError::argument(
                "DASH manifest",
                "unterminated XML processing instruction",
            ));
        };
        self.pos += end + 2;
        Ok(())
    }

    fn parse_element(&mut self, depth: usize) -> Result<XmlElement, MediaError> {
        if depth > MAX_XML_DEPTH {
            return Err(MediaError::argument(
                "DASH manifest",
                "XML nesting depth exceeds limit",
            ));
        }
        self.element_count += 1;
        if self.element_count > MAX_XML_ELEMENTS {
            return Err(MediaError::argument(
                "DASH manifest",
                "XML element count exceeds limit",
            ));
        }

        if !self.rest().starts_with('<')
            || self.rest().starts_with("</")
            || self.rest().starts_with("<!")
        {
            return Err(MediaError::argument(
                "DASH manifest",
                "expected XML start tag",
            ));
        }
        self.pos += 1;
        let raw_name = self.read_name()?;
        let local_name = strip_namespace(raw_name).to_owned();
        let mut attrs = HashMap::new();

        loop {
            self.skip_ws();
            if self.rest().starts_with("/>") {
                self.pos += 2;
                return Ok(XmlElement {
                    name: local_name,
                    attrs,
                    children: Vec::new(),
                    text: String::new(),
                });
            }
            if self.rest().starts_with('>') {
                self.pos += 1;
                break;
            }
            if self.rest().is_empty() {
                return Err(MediaError::argument(
                    "DASH manifest",
                    "unterminated XML start tag",
                ));
            }
            let attr_raw = self.read_name()?;
            let attr_name = strip_namespace(attr_raw).to_owned();
            self.skip_ws();
            if !self.rest().starts_with('=') {
                return Err(MediaError::argument(
                    "DASH manifest",
                    "expected '=' after XML attribute name",
                ));
            }
            self.pos += 1;
            self.skip_ws();
            let value = self.read_attr_value()?;
            attrs.insert(attr_name, value);
        }

        let mut children = Vec::new();
        let mut text = String::new();

        loop {
            if self.rest().is_empty() {
                return Err(MediaError::argument(
                    "DASH manifest",
                    format!("unclosed XML element <{local_name}>"),
                ));
            }
            if self.rest().starts_with("</") {
                self.pos += 2;
                let close_raw = self.read_name()?;
                let close_local = strip_namespace(close_raw);
                self.skip_ws();
                if !self.rest().starts_with('>') {
                    return Err(MediaError::argument(
                        "DASH manifest",
                        "unterminated XML closing tag",
                    ));
                }
                self.pos += 1;
                if close_local != local_name {
                    return Err(MediaError::argument(
                        "DASH manifest",
                        format!("mismatched XML closing tag </{close_local}> for <{local_name}>"),
                    ));
                }
                break;
            } else if self.rest().starts_with("<!--") {
                self.skip_comment()?;
            } else if self.rest().starts_with("<?") {
                self.skip_pi()?;
            } else if self.rest().starts_with("<![CDATA[") {
                self.pos += 9;
                let Some(end) = self.rest().find("]]>") else {
                    return Err(MediaError::argument(
                        "DASH manifest",
                        "unterminated CDATA section",
                    ));
                };
                text.push_str(&self.rest()[..end]);
                self.pos += end + 3;
            } else if self.rest().starts_with('<') {
                children.push(self.parse_element(depth + 1)?);
            } else {
                let next_lt = self.rest().find('<').unwrap_or(self.rest().len());
                let raw_text = &self.rest()[..next_lt];
                self.pos += next_lt;
                text.push_str(&unescape_xml(raw_text)?);
            }
        }

        Ok(XmlElement {
            name: local_name,
            attrs,
            children,
            text,
        })
    }

    fn read_name(&mut self) -> Result<&'a str, MediaError> {
        let start = self.pos;
        for (offset, ch) in self.rest().char_indices() {
            if offset == 0 {
                if !(ch.is_ascii_alphabetic() || ch == '_' || ch == ':') {
                    return Err(MediaError::argument("DASH manifest", "invalid XML name"));
                }
            } else if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':')) {
                self.pos = start + offset;
                return Ok(&self.src[start..self.pos]);
            }
        }
        self.pos = self.src.len();
        if self.pos == start {
            return Err(MediaError::argument("DASH manifest", "expected XML name"));
        }
        Ok(&self.src[start..self.pos])
    }

    fn read_attr_value(&mut self) -> Result<String, MediaError> {
        let quote = match self.rest().as_bytes().first() {
            Some(b'"') => '"',
            Some(b'\'') => '\'',
            _ => {
                return Err(MediaError::argument(
                    "DASH manifest",
                    "expected quoted XML attribute value",
                ));
            }
        };
        self.pos += 1;
        let Some(end) = self.rest().find(quote) else {
            return Err(MediaError::argument(
                "DASH manifest",
                "unterminated XML attribute value",
            ));
        };
        let raw = &self.rest()[..end];
        self.pos += end + 1;
        unescape_xml(raw)
    }
}

fn strip_namespace(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, local)| local)
}

fn unescape_xml(raw: &str) -> Result<String, MediaError> {
    if !raw.contains('&') {
        return Ok(raw.to_owned());
    }
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some((before, after_amp)) = rest.split_once('&') {
        out.push_str(before);
        let Some((entity, tail)) = after_amp.split_once(';') else {
            return Err(MediaError::argument(
                "DASH manifest",
                "unterminated XML character reference",
            ));
        };
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            num if num.starts_with("#x") || num.starts_with("#X") => {
                let code = u32::from_str_radix(&num[2..], 16)
                    .map_err(|_| MediaError::argument("DASH manifest", "invalid hex XML entity"))?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    MediaError::argument("DASH manifest", "invalid Unicode XML entity")
                })?;
                out.push(ch);
            }
            num if num.starts_with('#') => {
                let code: u32 = num[1..].parse().map_err(|_| {
                    MediaError::argument("DASH manifest", "invalid decimal XML entity")
                })?;
                let ch = char::from_u32(code).ok_or_else(|| {
                    MediaError::argument("DASH manifest", "invalid Unicode XML entity")
                })?;
                out.push(ch);
            }
            _ => {
                return Err(MediaError::argument(
                    "DASH manifest",
                    "unsupported custom XML entity",
                ));
            }
        }
        rest = tail;
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const SAMPLE_MPD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT1M30.4S">
  <BaseURL>https://cdn.example.com/media/</BaseURL>
  <Period id="p0">
    <AdaptationSet id="1" contentType="video" mimeType="video/mp4" frameRate="30000/1001">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="init-$RepresentationID$.m4s" media="seg-$RepresentationID$-$Number$.m4s" />
      <Representation id="v1080" codecs="avc1.640028" width="1920" height="1080" bandwidth="5000000" />
      <Representation id="v720" codecs="avc1.4d401f" width="1280" height="720" bandwidth="2500000" frameRate="60" />
    </AdaptationSet>
    <AdaptationSet id="2" contentType="audio" mimeType="audio/mp4" lang="en">
      <SegmentList timescale="1000" duration="4000">
        <Initialization sourceURL="audio/init.m4s" />
        <SegmentURL media="audio/seg1.m4s" />
        <SegmentURL media="audio/seg2.m4s" />
      </SegmentList>
      <Representation id="a128" codecs="mp4a.40.2" bandwidth="128000" />
    </AdaptationSet>
    <AdaptationSet id="3" contentType="text" mimeType="text/vtt" lang="en">
      <Representation id="sub-en" bandwidth="1000" />
    </AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn parses_multi_representation_mpd_into_probe_result() {
        let source = "https://cdn.example.com/videos/demo_clip.mpd";
        let manifest = parse_dash_manifest(SAMPLE_MPD.as_bytes(), source).unwrap();
        assert_eq!(manifest.manifest_type.as_deref(), Some("static"));
        assert_eq!(manifest.duration_seconds, Some(90));
        assert_eq!(manifest.representations.len(), 4);

        let v1080 = &manifest.representations[0];
        assert_eq!(v1080.id, "v1080");
        assert_eq!(v1080.height, Some(1080));
        assert_eq!(v1080.width, Some(1920));
        assert_eq!(
            v1080.segment_template.as_ref().and_then(|t| t.timescale),
            Some(1000)
        );
        assert!((v1080.frame_rate.unwrap() - 29.97).abs() < 0.05);

        let a128 = &manifest.representations[2];
        assert_eq!(
            a128.segment_list
                .as_ref()
                .map(|list| list.segment_urls.len()),
            Some(2)
        );
        assert_eq!(
            a128.segment_list
                .as_ref()
                .and_then(|list| list.initialization_url.as_deref()),
            Some("https://cdn.example.com/media/audio/init.m4s")
        );

        let probe = dash_manifest_to_probe(&manifest, source);
        assert_eq!(probe.extractor, "dash-native");
        assert_eq!(probe.title, "demo clip");
        assert_eq!(probe.duration_seconds, Some(90));
        assert_eq!(probe.formats.len(), 3);
        assert_eq!(probe.formats[0].format_id, "v1080");
        assert_eq!(probe.formats[1].format_id, "v720");
        assert_eq!(probe.formats[2].format_id, "a128");
        assert!(probe.formats[2].is_audio_only);
        assert_eq!(probe.audio_tracks.len(), 1);
        assert_eq!(probe.audio_tracks[0].language, "en");
        assert_eq!(probe.subtitles.len(), 1);
        assert_eq!(probe.subtitles[0].lang, "en");
    }

    #[test]
    fn detects_dash_manifest_urls() {
        assert!(is_dash_manifest_url("https://example.com/live/stream.mpd"));
        assert!(is_dash_manifest_url(
            "https://example.com/video/MASTER.MPD?token=abc"
        ));
        assert!(!is_dash_manifest_url("https://example.com/video.mp4"));
        assert!(!is_dash_manifest_url("file:///C:/temp/video.mpd"));
    }

    #[test]
    fn rejects_xxe_oversized_malformed_and_ssrf_manifests() {
        let source = "https://cdn.example.com/stream.mpd";

        let xxe = br#"<?xml version="1.0"?>
<!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>
<MPD><Period></Period></MPD>"#;
        assert!(parse_dash_manifest(xxe, source).is_err());

        let oversized = vec![b' '; MAX_DASH_MANIFEST_BYTES + 1];
        assert!(parse_dash_manifest(&oversized, source).is_err());

        let malformed = b"<MPD><Period></MPD>";
        assert!(parse_dash_manifest(malformed, source).is_err());

        let ssrf =
            br#"<MPD><BaseURL>http://127.0.0.1:8080/internal/</BaseURL><Period></Period></MPD>"#;
        assert!(parse_dash_manifest(ssrf, source).is_err());

        let ssrf_private =
            br#"<MPD><BaseURL>http://169.254.169.254/latest/meta-data/</BaseURL><Period></Period></MPD>"#;
        assert!(parse_dash_manifest(ssrf_private, source).is_err());
    }

    #[tokio::test]
    async fn probes_dash_manifest_over_localhost_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT45S">
  <Period id="0">
    <AdaptationSet mimeType="video/mp4">
      <Representation id="hd" codecs="avc1.64001f" width="1280" height="720" bandwidth="2000000" />
    </AdaptationSet>
  </Period>
</MPD>"#;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });

        let url = format!("http://{addr}/live/test_stream.mpd");
        let probe = probe_dash_url_with_loopback(&url, &ProbeOptions::default(), true)
            .await
            .unwrap();
        assert_eq!(probe.extractor, "dash-native");
        assert_eq!(probe.duration_seconds, Some(45));
        assert_eq!(probe.formats.len(), 1);
        assert_eq!(probe.formats[0].format_id, "hd");
        assert_eq!(probe.formats[0].height, Some(720));

        server.await.unwrap();
    }

    #[test]
    fn skips_dash_trickplay_adaptation_sets() {
        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT60S">
  <Period id="0">
    <AdaptationSet id="trick1" contentType="video" mimeType="video/mp4">
      <EssentialProperty schemeIdUri="http://dashif.org/guidelines/trickmode" value="1" />
      <Representation id="trick-720" codecs="avc1.64001f" width="1280" height="720" bandwidth="500000" />
    </AdaptationSet>
    <AdaptationSet id="trick2" contentType="video" mimeType="video/mp4">
      <Role schemeIdUri="urn:mpeg:dash:role:2011" value="trick" />
      <Representation id="trick-role" codecs="avc1.64001f" width="640" height="360" bandwidth="200000" />
    </AdaptationSet>
    <AdaptationSet id="main" contentType="video" mimeType="video/mp4">
      <Representation id="main-1080" codecs="avc1.640028" width="1920" height="1080" bandwidth="5000000" />
    </AdaptationSet>
  </Period>
</MPD>"#;
        let manifest =
            parse_dash_manifest(mpd.as_bytes(), "https://cdn.example.com/video.mpd").unwrap();
        assert_eq!(manifest.representations.len(), 1);
        assert_eq!(manifest.representations[0].id, "main-1080");
    }

    #[test]
    fn rejects_dash_content_protection_drm_schemes() {
        let source = "https://cdn.example.com/protected/dash.mpd";
        let cases = [
            (
                "cenc",
                r#"<ContentProtection value="cenc" schemeIdUri="urn:mpeg:dash:mp4protection:2011" cenc:default_KID="00112233-4455-6677-8899-aabbccddeeff" />"#,
            ),
            (
                "widevine",
                r#"<ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"><cenc:pssh>AAAA</cenc:pssh></ContentProtection>"#,
            ),
            (
                "playready",
                r#"<ContentProtection schemeIdUri="urn:uuid:9a04f079-9840-4286-ab92-e65be0885f95" />"#,
            ),
            (
                "fairplay",
                r#"<ContentProtection schemeIdUri="urn:uuid:94ce86fb-07ff-4f43-adb8-93d2fa968ca2" />"#,
            ),
            (
                "clearkey",
                r#"<ContentProtection schemeIdUri="urn:uuid:e2719d58-a985-b3c9-781a-b030af78d30e" />"#,
            ),
            (
                "marlin",
                r#"<ContentProtection schemeIdUri="urn:uuid:5e629af5-38da-4063-8977-97ffbd9902d4" />"#,
            ),
        ];

        for (label, cp_tag) in cases {
            let mpd = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT30S">
  <Period id="0">
    <AdaptationSet mimeType="video/mp4">
      {cp_tag}
      <Representation id="v1080" codecs="avc1.640028" width="1920" height="1080" bandwidth="5000000" />
    </AdaptationSet>
  </Period>
</MPD>"#
            );
            let err = parse_dash_manifest(mpd.as_bytes(), source).unwrap_err();
            assert!(
                matches!(err, MediaError::DrmProtected(ref msg) if msg == crate::DRM_PROTECTED_MESSAGE),
                "expected DrmProtected for {label}, got {err:?}"
            );
        }

        // Representation-level DRM with missing Representation id must still return DrmProtected.
        let rep_level_drm = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD type="static" mediaPresentationDuration="PT30S">
  <Period id="0">
    <AdaptationSet mimeType="video/mp4">
      <Representation codecs="avc1.640028" width="1920" height="1080" bandwidth="5000000">
        <ContentProtection schemeIdUri="urn:uuid:EDEF8BA9-79D6-4ACE-A3C8-27DCD51D21ED" />
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;
        let err = parse_dash_manifest(rep_level_drm.as_bytes(), source).unwrap_err();
        assert!(matches!(err, MediaError::DrmProtected(_)));
    }

    #[tokio::test]
    async fn dash_native_probe_defers_to_ytdlp_on_missing_or_punctuated_or_duplicate_ids() {
        async fn serve_and_probe(body: &'static str) -> Result<MediaProbeResult, MediaError> {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            });
            let url = format!("http://{addr}/stream.mpd");
            let result = probe_dash_url_with_loopback(&url, &ProbeOptions::default(), true).await;
            server.await.unwrap();
            result
        }

        let missing_id = r#"<?xml version="1.0"?>
<MPD type="static"><Period><AdaptationSet mimeType="video/mp4">
  <Representation codecs="avc1.64001f" width="1280" height="720" bandwidth="2000000" />
</AdaptationSet></Period></MPD>"#;
        assert!(matches!(
            serve_and_probe(missing_id).await,
            Err(MediaError::InvalidArgument { .. })
        ));

        for punctuated in [
            r#"<?xml version="1.0"?><MPD type="static"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v+720" width="1280" height="720" bandwidth="2000000" /></AdaptationSet></Period></MPD>"#,
            r#"<?xml version="1.0"?><MPD type="static"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v/720" width="1280" height="720" bandwidth="2000000" /></AdaptationSet></Period></MPD>"#,
            r#"<?xml version="1.0"?><MPD type="static"><Period><AdaptationSet mimeType="video/mp4"><Representation id="v:720" width="1280" height="720" bandwidth="2000000" /></AdaptationSet></Period></MPD>"#,
            r#"<?xml version="1.0"?><MPD type="static"><Period id="p1"><AdaptationSet mimeType="video/mp4"><Representation id="same" width="1280" height="720" bandwidth="2000000" /></AdaptationSet></Period><Period id="p2"><AdaptationSet mimeType="video/mp4"><Representation id="same" width="1920" height="1080" bandwidth="4000000" /></AdaptationSet></Period></MPD>"#,
        ] {
            assert!(
                matches!(
                    serve_and_probe(punctuated).await,
                    Err(MediaError::InvalidArgument { .. })
                ),
                "expected fallback argument error for manifest: {punctuated}"
            );
        }

        // Subtitle missing id must not block native probe when playable representations have clean IDs.
        let subtitle_without_id = r#"<?xml version="1.0"?>
<MPD type="static"><Period>
  <AdaptationSet mimeType="video/mp4"><Representation id="v720" width="1280" height="720" bandwidth="2000000" /></AdaptationSet>
  <AdaptationSet contentType="text" mimeType="text/vtt" lang="en"><Representation bandwidth="1000" /></AdaptationSet>
</Period></MPD>"#;
        let ok = serve_and_probe(subtitle_without_id).await.unwrap();
        assert_eq!(ok.formats.len(), 1);
        assert_eq!(ok.formats[0].format_id, "v720");
    }
}
