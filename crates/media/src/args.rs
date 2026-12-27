use std::{
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use slipstream_protocol::{
    validate_http_proxy_url, validate_http_url, validate_safe_filename_component, MediaContainer,
};

use crate::MediaError;

const YTDLP_FLAGS: &[&str] = &[
    "--ignore-config",
    "--no-config-locations",
    "--no-cache-dir",
    "--cache-dir",
    "--add-header",
    "--force-ipv4",
    "--no-exec",
    "--no-warnings",
    "--js-runtimes",
    "--no-js-runtimes",
    "--skip-download",
    "--dump-single-json",
    "--no-playlist",
    "--yes-playlist",
    "--flat-playlist",
    "--ignore-errors",
    "--playlist-items",
    "-f",
    "--format-sort",
    "--format-sort-force",
    "--ffmpeg-location",
    "--merge-output-format",
    "-o",
    "--newline",
    "--progress",
    "--progress-template",
    "--retries",
    "--fragment-retries",
    "--concurrent-fragments",
    "--write-subs",
    "--write-auto-subs",
    "--sub-langs",
    "--sub-format",
    "--write-thumbnail",
    "--convert-thumbnails",
    "--add-metadata",
    "--sponsorblock-remove",
    "--embed-chapters",
    "--split-chapters",
    "--embed-thumbnail",
    "--download-sections",
    "--no-cookies",
    "--",
];
const PRIVILEGED_YTDLP_FLAGS: &[&str] = &["--proxy", "--cookies-from-browser", "--cookies"];
pub const COOKIE_BROWSERS: &[&str] = &["chrome", "edge", "brave", "firefox"];
pub const SPONSORBLOCK_CATEGORIES: &[&str] = &[
    "sponsor",
    "intro",
    "outro",
    "selfpromo",
    "preview",
    "filler",
    "interaction",
    "music_offtopic",
];
const FFMPEG_FLAGS: &[&str] = &[
    "-hide_banner",
    "-nostdin",
    "-y",
    "-progress",
    "-nostats",
    "-xerror",
    "-abort_on",
    "-i",
    "-map",
    "-c",
    "-c:v",
    "-c:V",
    "-c:a",
    "-c:s",
    "-b:a",
    "-compression_level",
    "-q:a",
    "-ss",
    "-t",
    "-map_chapters",
    "-map_metadata",
    "-id3v2_version",
    "-metadata",
    "-movflags",
    "-vn",
    "-af",
    "-f",
    "--",
];

pub(crate) const DOWNLOAD_PROGRESS_PREFIX: &str = "SLIPSTREAM|";
pub(crate) const LOUDNORM_FILTER: &str = "loudnorm=I=-16:TP=-1.5:LRA=11";
const DOWNLOAD_TEMPLATE: &str = "media-%(autonumber)06d.%(ext)s";
// The playlist index can repeat in nested playlists. With one input URL,
// yt-dlp's autonumber advances across all downloads in the invocation.
const PLAYLIST_TEMPLATE: &str = "media-%(playlist_index,autonumber)06d-%(autonumber)06d.%(ext)s";
const DOWNLOAD_PROGRESS_TEMPLATE: &str = concat!(
    "download:SLIPSTREAM|",
    "%(progress.downloaded_bytes)s|%(progress.total_bytes)s|",
    "%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s",
);

macro_rules! capped_video_selector {
    ($height:literal) => {
        concat!(
            "bestvideo*[height<=",
            $height,
            "]+bestaudio/bestvideo*[height<=",
            $height,
            "]",
        )
    };
}

pub fn validate_ytdlp_flag(flag: &str) -> Result<(), MediaError> {
    if YTDLP_FLAGS.contains(&flag) {
        Ok(())
    } else {
        Err(MediaError::argument("yt-dlp flag", flag))
    }
}

pub fn validate_ffmpeg_flag(flag: &str) -> Result<(), MediaError> {
    let indexed = [
        "-disposition:v:",
        "-metadata:s:s:",
        "-metadata:s:t:",
        "-c:s:",
    ]
    .iter()
    .any(|prefix| {
        flag.strip_prefix(prefix).is_some_and(|index| {
            index.parse::<u32>().is_ok() && index.bytes().all(|b| b.is_ascii_digit())
        })
    });
    if FFMPEG_FLAGS.contains(&flag) || indexed {
        Ok(())
    } else {
        Err(MediaError::argument("FFmpeg flag", flag))
    }
}

pub fn validate_ffmpeg_audio_filter(filter: &str) -> Result<(), MediaError> {
    if filter == LOUDNORM_FILTER {
        Ok(())
    } else {
        Err(MediaError::argument("FFmpeg audio filter", filter))
    }
}

/// Accepts an ID or a selection composed of IDs using yt-dlp's '+' and '/' operators.
pub fn validate_format_id(format: &str) -> Result<(), MediaError> {
    let valid = format.len() <= 256
        && format.split(['+', '/']).all(|part| {
            part.as_bytes()
                .first()
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                && part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        });
    if valid {
        Ok(())
    } else {
        Err(MediaError::argument("format ID", format))
    }
}

pub fn validate_playlist_items(items: &str) -> Result<(), MediaError> {
    let index =
        |s: &str| s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u32>().is_ok_and(|n| n > 0);
    if items.len() <= 512
        && items.split(',').all(|part| match part.split_once('-') {
            Some((first, last)) => index(first) && index(last),
            None => index(part),
        })
    {
        Ok(())
    } else {
        Err(MediaError::argument("playlist items", items))
    }
}

pub fn validate_subtitle_language(lang: &str) -> Result<(), MediaError> {
    if lang.len() <= 64
        && lang
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        Ok(())
    } else {
        Err(MediaError::argument("subtitle language", lang))
    }
}

/// Validates a literal output filename. Template substitutions are generated inside this module.
pub fn validate_output_template(template: &str) -> Result<(), MediaError> {
    validate_filename(template)?;
    if template.starts_with('-')
        || template.contains("..")
        || template.contains("$(")
        || template.contains(['%', '\u{0060}'])
    {
        return Err(MediaError::argument("yt-dlp output template", template));
    }
    Ok(())
}

pub(crate) fn validate_filename(name: &str) -> Result<(), MediaError> {
    validate_safe_filename_component(name)?;
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CONIN$" | "CONOUT$")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix)
                .is_some_and(|rest| matches!(rest, "¹" | "²" | "³"))
        });
    if reserved {
        return Err(slipstream_protocol::PathSecurityError::ReservedDeviceName.into());
    }
    Ok(())
}

/// Validates a local path before handing it to FFmpeg's URL-based argument parser.
pub fn validate_local_path(path: &Path) -> Result<(), MediaError> {
    let raw = path
        .to_str()
        .ok_or_else(|| MediaError::argument("local path", path.to_string_lossy()))?;
    let invalid = || MediaError::argument("local path", raw);

    // Windows canonicalization returns drive paths with the verbatim prefix.
    // Device paths and UNC paths are excluded, including verbatim UNC paths.
    let raw_path = if cfg!(windows) {
        raw.strip_prefix(r"\\?\").unwrap_or(raw)
    } else {
        raw
    };
    let bytes = raw_path.as_bytes();
    let has_drive = cfg!(windows)
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':');
    let path_body = if has_drive {
        let tail = &raw_path[2..];
        tail.strip_prefix(['/', '\\']).ok_or_else(invalid)?
    } else {
        if raw.starts_with(r"\\?\")
            || raw_path.starts_with(['\\', '-'])
            || raw_path.starts_with("//")
        {
            return Err(invalid());
        }
        raw_path.strip_prefix('/').unwrap_or(raw_path)
    };
    // Validate components lexically, before Path can normalize away any traversal.
    for component in path_body.split(['/', '\\']) {
        validate_filename(component)?;
    }
    Ok(())
}

/// Use ordinary drive paths at the sidecar boundary, keeping canonical paths for
/// filesystem operations and equality checks.
pub(crate) fn sidecar_path(path: &Path) -> Result<PathBuf, MediaError> {
    validate_local_path(path)?;
    if cfg!(windows) {
        if let Some(drive_path) = path.to_str().and_then(|path| path.strip_prefix(r"\\?\")) {
            // Validation only accepts this prefix on absolute drive paths.
            return Ok(PathBuf::from(drive_path));
        }
    }
    Ok(path.to_owned())
}

#[derive(Debug, Clone)]
pub struct BuildYtDlpArgs {
    args: Vec<OsString>,
}

pub fn ensure_default_user_agent(headers: &HashMap<String, String>) -> HashMap<String, String> {
    let mut headers = headers.clone();
    if !headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("user-agent"))
    {
        headers.insert(
            "User-Agent".into(),
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
        );
    }
    headers
}

pub(crate) fn is_youtube_url(url: &str) -> bool {
    let Ok(parsed) = validate_http_url(url) else {
        return false;
    };
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    ["youtube.com", "youtu.be", "youtube-nocookie.com"]
        .iter()
        .any(|domain| {
            host == *domain || host.strip_suffix(domain).is_some_and(|p| p.ends_with('.'))
        })
}

/// Injects the default desktop User-Agent unless the caller already set one or
/// the target is YouTube (where overriding `User-Agent` via `--add-header`
/// breaks `yt-dlp`'s internal client spoofing and triggers 403/SABR stalls).
pub fn ensure_default_user_agent_for_url(
    url: &str,
    headers: &HashMap<String, String>,
) -> HashMap<String, String> {
    if is_youtube_url(url) {
        headers
            .iter()
            .filter(|(name, _)| !name.eq_ignore_ascii_case("user-agent"))
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    } else {
        ensure_default_user_agent(headers)
    }
}

pub(crate) fn is_http_403_error(error: &MediaError) -> bool {
    fn boundary(character: char) -> bool {
        !character.is_alphanumeric() && character != '_'
    }

    matches!(
        error,
        MediaError::ToolFailed { tool: "yt-dlp", stderr, .. }
            if stderr.lines().any(|line| {
                ["HTTP Error 403", "403: Forbidden"].into_iter().any(|marker| {
                    line.match_indices(marker).any(|(start, _)| {
                        line[..start].chars().next_back().is_none_or(boundary)
                            && line[start + marker.len()..].chars().next().is_none_or(boundary)
                    })
                })
            })
    )
}

/// Returns `true` when `yt-dlp` stderr indicates a YouTube cookie / session
/// reload error (e.g. `"The page needs to be reloaded"`) that often resolves
/// when retried once without browser cookies.
pub fn is_youtube_cookie_reload_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase().replace('’', "'");
    [
        "page needs to be reloaded",
        "reload the page",
        "cookies are no longer valid",
        "youtube cookies are no longer valid",
        "session has expired",
        "account has been logged out",
        "sign in to confirm your age",
        "sign in to confirm you're not a bot",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

pub(crate) fn is_youtube_cookie_reload_error(error: &MediaError) -> bool {
    matches!(
        error,
        MediaError::ToolFailed { tool: "yt-dlp", stderr, .. }
            if is_youtube_cookie_reload_stderr(stderr)
    )
}

pub(crate) fn protect_ytdlp_error(
    mut error: MediaError,
    proxy: Option<&str>,
    cookies_from_browser: Option<&str>,
    cookies_file: Option<&Path>,
) -> MediaError {
    let private_proxy = proxy
        .and_then(|raw| validate_http_url(raw).ok())
        .is_some_and(|url| !url.username().is_empty() || url.password().is_some());
    if let (true, MediaError::ToolFailed { tool, stderr, .. }) = (
        private_proxy || cookies_from_browser.is_some() || cookies_file.is_some(),
        &mut error,
    ) {
        *stderr = format!("{tool} failed while using private network credentials");
    }
    error
}

fn media_header<'a>(name: &str, value: &'a str) -> Result<(&'static str, &'a str), MediaError> {
    let name = ["Referer", "Origin", "User-Agent", "Accept-Language"]
        .into_iter()
        .find(|allowed| allowed.eq_ignore_ascii_case(name))
        .ok_or_else(|| MediaError::argument("yt-dlp header", name))?;
    if value.is_empty() || value.len() > 2048 || value.bytes().any(|b| b.is_ascii_control()) {
        return Err(MediaError::argument("yt-dlp header value", name));
    }
    if name == "Origin" {
        let value = value.trim();
        if validate_http_url(value)?.origin().ascii_serialization() != value {
            return Err(MediaError::argument("yt-dlp header value", name));
        }
        return Ok((name, value));
    }
    if name == "Referer" {
        validate_http_url(value)?;
    }
    Ok((name, value))
}

pub fn canonical_media_headers(
    headers: &HashMap<String, String>,
) -> Result<Vec<(String, String)>, MediaError> {
    let mut canonical = headers
        .iter()
        .map(|(name, value)| media_header(name, value))
        .collect::<Result<Vec<_>, _>>()?;
    canonical.sort_unstable();
    canonical.dedup();
    if let Some(duplicate) = canonical.windows(2).find(|pair| pair[0].0 == pair[1].0) {
        return Err(MediaError::argument(
            "duplicate yt-dlp header",
            duplicate[0].0,
        ));
    }
    Ok(canonical
        .into_iter()
        .map(|(name, value)| (name.into(), value.into()))
        .collect())
}

impl BuildYtDlpArgs {
    pub fn js_runtime(mut self, runtime: &crate::jsruntime::JsRuntime) -> Result<Self, MediaError> {
        self.flag("--no-js-runtimes");
        self.option("--js-runtimes", runtime.argument()?);
        Ok(self)
    }

    pub(crate) fn skip_download(mut self) -> Self {
        self.flag("--skip-download");
        self
    }

    pub(crate) fn audio_language(
        mut self,
        language: &str,
        format: Option<&str>,
        audio_only: bool,
        max_height: Option<u32>,
    ) -> Result<Self, MediaError> {
        validate_subtitle_language(language)?;
        let language = language.to_ascii_lowercase().replace('_', "-");
        let filter = format!("[language^={language}]");
        let height = max_height
            .map(|n| format!("[height<={n}]"))
            .unwrap_or_default();
        let audio = format!("bestaudio{filter}");
        let selector = match format {
            Some(id) if !id.contains('/') => {
                validate_format_id(id)?;
                if audio_only || id.contains('+') {
                    format!("{id}{filter}")
                } else {
                    format!("{id}{filter}/{id}[acodec=none]+{audio}")
                }
            }
            Some(id) => return Err(MediaError::argument("format ID with audio language", id)),
            None if audio_only => format!("{audio}/best{filter}"),
            None => format!("bestvideo{height}+{audio}/best{height}{filter}"),
        };
        self.option("-f", selector);
        Ok(self)
    }
    pub fn probe(playlist: bool) -> Self {
        let mut builder = Self::base();
        builder.flag("--dump-single-json");
        if playlist {
            builder.flag("--yes-playlist");
            builder.flag("--flat-playlist");
        } else {
            builder.flag("--no-playlist");
        }
        builder
    }

    pub fn download(playlist: bool) -> Self {
        let mut builder = Self::base();
        builder.flag(if playlist {
            "--yes-playlist"
        } else {
            "--no-playlist"
        });
        builder.flag("--newline");
        builder.flag("--progress");
        let progress_template = if playlist {
            format!(
                "{DOWNLOAD_PROGRESS_TEMPLATE}|%(autonumber)s|%(info.n_entries)s|%(info.format_id)s"
            )
        } else {
            DOWNLOAD_PROGRESS_TEMPLATE.to_owned()
        };
        builder.option("--progress-template", progress_template);
        builder.option(
            "--progress-template",
            "postprocess:SLIPSTREAM_POSTPROCESS:%(progress.status)s",
        );
        if playlist {
            builder.flag("--ignore-errors");
            builder.option("-o", PLAYLIST_TEMPLATE);
        } else {
            builder.option("-o", DOWNLOAD_TEMPLATE);
        }
        builder
    }

    pub fn track_stream_progress(mut self) -> Self {
        let stream_template = format!("{DOWNLOAD_PROGRESS_TEMPLATE}|1|1|%(info.format_id)s");
        if let Some(index) = self
            .args
            .iter()
            .position(|arg| arg == "--progress-template")
        {
            if let Some(slot) = self.args.get_mut(index + 1) {
                if slot == DOWNLOAD_PROGRESS_TEMPLATE {
                    *slot = stream_template.into();
                }
            }
        } else {
            self.option("--progress-template", stream_template);
        }
        self
    }

    pub fn retries(mut self, count: u32) -> Self {
        self.option("--retries", count.to_string());
        self
    }

    pub fn fragment_retries(mut self, count: u32) -> Self {
        self.option("--fragment-retries", count.to_string());
        self
    }

    pub fn concurrent_fragments(mut self, count: u32) -> Self {
        self.option("--concurrent-fragments", count.to_string());
        self
    }

    pub fn force_ipv4(mut self) -> Self {
        self.flag("--force-ipv4");
        self
    }

    pub fn format(mut self, format: &str) -> Result<Self, MediaError> {
        validate_format_id(format)?;
        self.option("-f", format);
        Ok(self)
    }

    pub fn playlist_video(mut self, max_height: Option<u32>) -> Result<Self, MediaError> {
        let selector = match max_height {
            None => "bestvideo*+bestaudio/bestvideo*",
            Some(2160) => capped_video_selector!(2160),
            Some(1440) => capped_video_selector!(1440),
            Some(1080) => capped_video_selector!(1080),
            Some(720) => capped_video_selector!(720),
            Some(480) => capped_video_selector!(480),
            Some(360) => capped_video_selector!(360),
            Some(height) => {
                return Err(MediaError::argument(
                    "maximum video height",
                    height.to_string(),
                ))
            }
        };
        // Keep extractor and codec preferences from overriding video height.
        self.flag("--format-sort-force");
        self.option("--format-sort", "height");
        self.option("-f", selector);
        Ok(self)
    }

    pub fn merge_output_format(mut self, target: Option<MediaContainer>) -> Self {
        let container = match target {
            Some(MediaContainer::Mp4) => "mp4",
            Some(MediaContainer::Mkv) => "mkv",
            Some(MediaContainer::Webm) => "webm",
            // yt-dlp checks the actual selected codecs, including fallback branches.
            _ => "mp4/webm/mkv",
        };
        self.option("--merge-output-format", container);
        self
    }

    pub fn playlist_items(mut self, items: &str) -> Result<Self, MediaError> {
        validate_playlist_items(items)?;
        self.option("--playlist-items", items);
        Ok(self)
    }

    pub fn output_template(mut self, filename: &str) -> Result<Self, MediaError> {
        validate_output_template(filename)?;
        if let Some(index) = self.args.iter().position(|arg| arg == "-o") {
            self.args[index + 1] = filename.into();
        } else {
            self.option("-o", filename);
        }
        Ok(self)
    }

    pub fn ffmpeg_location(mut self, binary: &Path) -> Result<Self, MediaError> {
        let binary = sidecar_path(binary)?;
        if !binary.is_absolute() {
            return Err(MediaError::argument(
                "FFmpeg executable path",
                binary.to_string_lossy(),
            ));
        }
        self.option("--ffmpeg-location", binary);
        Ok(self)
    }

    pub fn cache_dir(mut self, dir: &Path) -> Result<Self, MediaError> {
        let dir = sidecar_path(dir)?;
        let raw = dir.to_string_lossy();
        if !dir.is_absolute()
            || raw.contains(['%', '$'])
            || dir
                .components()
                .any(|part| part.as_os_str().to_string_lossy().starts_with('~'))
        {
            return Err(MediaError::argument(
                "yt-dlp cache directory",
                dir.to_string_lossy(),
            ));
        }
        self.args.retain(|arg| arg != "--no-cache-dir");
        self.option("--cache-dir", dir);
        Ok(self)
    }

    pub fn header(mut self, name: &str, value: &str) -> Result<Self, MediaError> {
        let (name, value) = media_header(name, value)?;
        self.option("--add-header", format!("{name}:{value}"));
        Ok(self)
    }

    pub fn headers(mut self, headers: &HashMap<String, String>) -> Result<Self, MediaError> {
        for (name, value) in canonical_media_headers(headers)? {
            self.option("--add-header", format!("{name}:{value}"));
        }
        Ok(self)
    }

    pub fn subtitles(mut self, languages: &[String]) -> Result<Self, MediaError> {
        if !languages.is_empty() {
            for lang in languages {
                validate_subtitle_language(lang)?;
            }
            // yt-dlp treats each language setting as a regular expression.
            let patterns: Vec<_> = languages.iter().map(|lang| format!("^{lang}$")).collect();
            self.flag("--write-subs");
            self.flag("--write-auto-subs");
            self.option("--sub-langs", patterns.join(","));
            self.option("--sub-format", "srt/vtt");
        }
        Ok(self)
    }

    pub fn write_thumbnail(mut self) -> Self {
        self.flag("--write-thumbnail");
        self
    }

    pub fn convert_thumbnail_to_png(mut self) -> Self {
        self.option("--convert-thumbnails", "png");
        self
    }

    pub fn add_metadata(mut self) -> Self {
        self.flag("--add-metadata");
        self
    }

    pub fn proxy(mut self, raw: &str) -> Result<Self, MediaError> {
        let url = validate_http_proxy_url(raw)
            .map_err(|_| MediaError::argument("proxy URL", "expected an HTTP or HTTPS proxy"))?;
        self.privileged_option("--proxy", url.as_str());
        Ok(self)
    }

    pub fn cookies_from_browser(mut self, browser: &str) -> Result<Self, MediaError> {
        if !COOKIE_BROWSERS.contains(&browser) {
            return Err(MediaError::argument("cookie browser", browser));
        }
        self.privileged_option("--cookies-from-browser", browser);
        Ok(self)
    }

    pub fn cookies_file(mut self, path: &Path) -> Result<Self, MediaError> {
        let validated = crate::cookiefile::validate_netscape_cookie_file(path)?;
        self.privileged_option("--cookies", validated.path());
        Ok(self)
    }

    /// Returns a copy of these arguments with all `--cookies` and
    /// `--cookies-from-browser` flags stripped and `--no-cookies` appended.
    pub fn without_cookies(&self) -> Self {
        let mut stripped = Vec::with_capacity(self.args.len() + 1);
        let mut iter = self.args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--cookies-from-browser" || arg == "--cookies" {
                let _ = iter.next();
                continue;
            }
            if arg == "--no-cookies" {
                continue;
            }
            stripped.push(arg.clone());
        }
        let mut out = Self { args: stripped };
        out.flag("--no-cookies");
        out
    }

    pub fn has_cookie_args(&self) -> bool {
        self.args
            .iter()
            .any(|arg| arg == "--cookies-from-browser" || arg == "--cookies")
    }

    pub fn sponsorblock_remove(mut self, categories: &[String]) -> Result<Self, MediaError> {
        for category in categories {
            if !SPONSORBLOCK_CATEGORIES.contains(&category.as_str()) {
                return Err(MediaError::argument("SponsorBlock category", category));
            }
        }
        if !categories.is_empty() {
            self.option("--sponsorblock-remove", categories.join(","));
        }
        Ok(self)
    }

    pub fn embed_chapters(mut self) -> Self {
        self.flag("--embed-chapters");
        self
    }

    pub fn split_chapters(mut self, playlist: bool) -> Self {
        self.flag("--split-chapters");
        let stem = if playlist {
            "%(playlist_index,autonumber)06d-%(autonumber)06d"
        } else {
            "%(autonumber)06d"
        };
        self.option(
            "-o",
            format!("chapter:media-{stem}-chapter-%(section_number)06d.%(ext)s"),
        );
        self
    }

    pub fn embed_thumbnail(mut self) -> Self {
        self.flag("--embed-thumbnail");
        self
    }

    pub fn download_sections(mut self, start: u64, end: u64) -> Result<Self, MediaError> {
        if start >= end {
            return Err(MediaError::argument(
                "clip range",
                "start must be before end",
            ));
        }
        let time = |seconds: u64| {
            format!(
                "{:02}:{:02}:{:02}",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            )
        };
        self.option(
            "--download-sections",
            format!("*{}-{}", time(start), time(end)),
        );
        Ok(self)
    }

    pub(crate) fn fractional_sections(mut self, start: f64, end: f64) -> Result<Self, MediaError> {
        validate_clip(start, end)?;
        self.option("--download-sections", format!("*{start:.6}-{end:.6}"));
        Ok(self)
    }

    pub fn build(mut self, url: &str) -> Result<Vec<OsString>, MediaError> {
        let url = validate_http_url(url)?;
        self.flag("--");
        self.args.push(url.as_str().into());
        Ok(self.args)
    }

    fn base() -> Self {
        let mut builder = Self { args: Vec::new() };
        for flag in [
            "--ignore-config",
            "--no-config-locations",
            "--no-cache-dir",
            "--no-exec",
            "--no-warnings",
        ] {
            builder.flag(flag);
        }
        builder
    }

    fn flag(&mut self, flag: &str) {
        debug_assert!(validate_ytdlp_flag(flag).is_ok());
        self.args.push(flag.into());
    }

    fn option(&mut self, flag: &str, value: impl Into<OsString>) {
        self.flag(flag);
        self.args.push(value.into());
    }

    fn privileged_option(&mut self, flag: &str, value: impl Into<OsString>) {
        debug_assert!(PRIVILEGED_YTDLP_FLAGS.contains(&flag));
        self.args.push(flag.into());
        self.args.push(value.into());
    }
}

pub(crate) fn validate_clip(start: f64, end: f64) -> Result<(), MediaError> {
    if start.is_finite()
        && end.is_finite()
        && start >= 0.0
        && end - start >= 0.000_001
        && end <= i64::MAX as f64 / 1_000_000.0
    {
        return Ok(());
    }
    Err(MediaError::argument(
        "clip range",
        "expected finite, nonnegative bounds with start before end",
    ))
}

#[derive(Debug, Clone)]
pub struct BuildFfmpegArgs {
    args: Vec<OsString>,
}

impl Default for BuildFfmpegArgs {
    fn default() -> Self {
        Self::new()
    }
}

impl BuildFfmpegArgs {
    pub fn new() -> Self {
        Self {
            args: [
                "-hide_banner",
                "-nostdin",
                "-y",
                "-progress",
                "pipe:1",
                "-nostats",
            ]
            .into_iter()
            .map(OsString::from)
            .collect(),
        }
    }

    pub fn local_input(mut self, path: &Path) -> Result<Self, MediaError> {
        self.input(path)?;
        Ok(self)
    }

    pub fn normalize_audio(mut self) -> Self {
        self.option("-af", LOUDNORM_FILTER);
        self
    }

    pub fn build(
        self,
        path: &Path,
        container: MediaContainer,
    ) -> Result<Vec<OsString>, MediaError> {
        self.output(path, container_muxer(container))
    }

    pub(crate) fn pcm_intermediate(self, path: &Path) -> Result<Vec<OsString>, MediaError> {
        self.output(path, "w64")
    }

    fn output(mut self, path: &Path, muxer: &'static str) -> Result<Vec<OsString>, MediaError> {
        self.option("-f", muxer);
        self.flag("--");
        self.args.push(sidecar_path(path)?.into());
        Ok(self.args)
    }

    pub(crate) fn input(&mut self, path: &Path) -> Result<(), MediaError> {
        // Force a standalone demuxer. Disguised playlists cannot select a
        // demuxer that opens additional URLs.
        self.input_with_demuxer(path, false)
    }

    pub(crate) fn chapter_input(&mut self, path: &Path) -> Result<(), MediaError> {
        self.option("-f", "ffmetadata");
        self.option("-i", sidecar_path(path)?);
        Ok(())
    }

    pub(crate) fn cover_art(
        &mut self,
        path: &Path,
        container: MediaContainer,
    ) -> Result<(), MediaError> {
        let mime = match extension(path).as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            _ => {
                return Err(MediaError::argument(
                    "cover art input",
                    path.to_string_lossy(),
                ))
            }
        };
        if container == MediaContainer::Mkv {
            // Only this validated local image may be passed to FFmpeg as an attachment.
            let cover = sidecar_path(path)?;
            self.args.extend([OsString::from("-attach"), cover.into()]);
            self.option("-metadata:s:t:0", format!("mimetype={mime}"));
            Ok(())
        } else {
            self.input(path)
        }
    }

    pub(crate) fn input_with_demuxer(
        &mut self,
        path: &Path,
        is_mpegts: bool,
    ) -> Result<(), MediaError> {
        let by_extension = local_demuxer(path)?;
        self.option(
            "-f",
            if is_mpegts && matches!(by_extension, "mov" | "matroska") {
                "mpegts"
            } else {
                by_extension
            },
        );
        self.option("-i", sidecar_path(path)?);
        Ok(())
    }

    pub(crate) fn flag(&mut self, flag: &str) {
        assert!(
            validate_ffmpeg_flag(flag).is_ok(),
            "internal FFmpeg flag was not allowlisted"
        );
        self.args.push(flag.into());
    }

    pub(crate) fn option(&mut self, flag: &str, value: impl Into<OsString>) {
        self.flag(flag);
        self.args.push(value.into());
    }
}

pub(crate) fn extension(path: &Path) -> String {
    path.extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

pub(crate) fn local_demuxer(path: &Path) -> Result<&'static str, MediaError> {
    validate_local_path(path)?;
    let demuxer = match extension(path).as_str() {
        "mp4" | "m4a" | "m4v" | "mov" | "3gp" => "mov",
        "mkv" | "webm" | "mka" => "matroska",
        "ogg" | "oga" | "ogv" | "opus" => "ogg",
        "mp3" => "mp3",
        "aac" => "aac",
        "wav" => "wav",
        "w64" => "w64",
        "flac" => "flac",
        "avi" => "avi",
        "flv" => "flv",
        "ts" | "m2ts" => "mpegts",
        "mpg" | "mpeg" => "mpeg",
        "srt" => "srt",
        "vtt" => "webvtt",
        "ass" | "ssa" => "ass",
        "jpg" | "jpeg" => "jpeg_pipe",
        "png" => "png_pipe",
        "webp" => "webp_pipe",
        _ => {
            return Err(MediaError::argument(
                "local media format",
                path.to_string_lossy(),
            ))
        }
    };
    Ok(demuxer)
}

pub(crate) fn container_extension(container: MediaContainer) -> &'static str {
    match container {
        MediaContainer::Mp4 => "mp4",
        MediaContainer::Mkv => "mkv",
        MediaContainer::Webm => "webm",
        MediaContainer::Mp3 => "mp3",
        MediaContainer::M4a => "m4a",
        MediaContainer::Flac => "flac",
        MediaContainer::Opus => "opus",
        MediaContainer::Wav => "wav",
    }
}

fn container_muxer(container: MediaContainer) -> &'static str {
    match container {
        MediaContainer::Mkv => "matroska",
        MediaContainer::M4a => "ipod",
        _ => container_extension(container),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phase4_flags_are_separate_and_strictly_validated() {
        let builder = BuildYtDlpArgs::download(false);
        let args: Vec<_> = builder
            .clone()
            .proxy("https://proxy.example:8443")
            .unwrap()
            .cookies_from_browser("brave")
            .unwrap()
            .sponsorblock_remove(&["sponsor".into(), "music_offtopic".into()])
            .unwrap()
            .embed_chapters()
            .split_chapters(false)
            .embed_thumbnail()
            .add_metadata()
            .download_sections(65, 3_662)
            .unwrap()
            .build("https://example.org/video")
            .unwrap();
        for (flag, value) in [
            ("--proxy", "https://proxy.example:8443/"),
            ("--cookies-from-browser", "brave"),
            ("--sponsorblock-remove", "sponsor,music_offtopic"),
            ("--download-sections", "*00:01:05-01:01:02"),
        ] {
            if PRIVILEGED_YTDLP_FLAGS.contains(&flag) {
                assert!(validate_ytdlp_flag(flag).is_err(), "{flag}");
            } else {
                validate_ytdlp_flag(flag).unwrap();
            }
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == flag && pair[1] == value));
        }
        for flag in [
            "--embed-chapters",
            "--split-chapters",
            "--embed-thumbnail",
            "--add-metadata",
        ] {
            validate_ytdlp_flag(flag).unwrap();
            assert!(args.iter().any(|arg| arg == flag));
        }
        for proxy in [
            "--exec",
            "socks5://proxy:8080",
            "http://proxy\n--exec",
            "http://proxy:0",
        ] {
            assert!(builder.clone().proxy(proxy).is_err());
        }
        for browser in ["chrome:/profile", "--exec", "Chrome", "safari"] {
            assert!(builder.clone().cookies_from_browser(browser).is_err());
        }
        for category in ["all", "sponsor,intro", "--exec", "sponsor\n"] {
            assert!(builder
                .clone()
                .sponsorblock_remove(&[category.into()])
                .is_err());
        }
        assert!(builder.clone().download_sections(10, 9).is_err());
        assert!(builder.download_sections(10, 10).is_err());
    }

    #[test]
    fn cookies_flag_is_privileged_and_validates_netscape_file() {
        assert!(validate_ytdlp_flag("--cookies").is_err());

        let path = std::env::temp_dir().join(format!(
            "slipstream-args-cookies-{}.txt",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(
            &path,
            "# Netscape HTTP Cookie File\n.example.org\tTRUE\t/\tTRUE\t1893456000\tsid\tval123\n",
        )
        .unwrap();

        let args = BuildYtDlpArgs::probe(false)
            .cookies_file(&path)
            .unwrap()
            .build("https://example.org/watch?v=1")
            .unwrap();
        let canonical = crate::cookiefile::validate_netscape_cookie_file(&path)
            .unwrap()
            .path()
            .as_os_str()
            .to_owned();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--cookies" && pair[1] == canonical));

        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        let protected = protect_ytdlp_error(
            MediaError::tool_failed(
                "yt-dlp",
                std::process::ExitStatus::from_raw(1),
                "raw secret cookie val123".into(),
            ),
            None,
            None,
            Some(&path),
        );
        assert!(!protected.to_string().contains("val123"));

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn http_403_retry_classifier_requires_a_distinct_status() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;

        for (stderr, expected) in [
            ("ERROR: HTTP Error 403: Forbidden", true),
            ("first line\nERROR: 403: Forbidden.", true),
            ("ERROR: HTTP Error 4031", false),
            ("ERROR: HTTP Error 4030", false),
            ("ERROR: video 1403: Forbidden", false),
            ("ERROR: 403: ForbiddenWords", false),
        ] {
            let error = MediaError::ToolFailed {
                tool: "yt-dlp",
                stderr: stderr.into(),
                status: std::process::ExitStatus::from_raw(1),
            };
            assert_eq!(is_http_403_error(&error), expected, "{stderr}");
        }
    }

    #[test]
    fn cache_directory_is_explicit_and_validated() {
        let url = "https://example.com/video";
        let dir = std::env::temp_dir().join("SlipStream Cache");
        let args = BuildYtDlpArgs::probe(false)
            .cache_dir(&dir)
            .unwrap()
            .build(url)
            .unwrap();
        assert!(!args.iter().any(|arg| arg == "--no-cache-dir"));
        let expected = sidecar_path(&dir).unwrap();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--cache-dir" && pair[1] == expected.as_os_str()));
        for invalid in [
            PathBuf::from("relative"),
            dir.join("..").join("cache"),
            dir.join("cache:stream"),
            dir.join("%TEMP%"),
            dir.join("$HOME"),
            dir.join("~someone").join("cache"),
        ] {
            assert!(BuildYtDlpArgs::probe(false).cache_dir(&invalid).is_err());
        }
    }

    #[test]
    fn header_names_are_allowlisted_and_values_are_literal_arguments() {
        let headers = HashMap::from([
            ("rEfErEr".into(), "https://example.com/page".into()),
            ("origin".into(), "https://example.com".into()),
            ("USER-AGENT".into(), "Player/1.0 (Platform; Device)".into()),
            ("accept-language".into(), "en-US,en;q=0.9".into()),
        ]);
        let args = BuildYtDlpArgs::probe(false)
            .headers(&headers)
            .unwrap()
            .build("https://example.com/video")
            .unwrap();
        for value in [
            "https://example.com/",
            "https://example.com/path",
            "https://example.com?query",
            "https://example.com#fragment",
            "https://user@example.com",
        ] {
            assert!(
                BuildYtDlpArgs::probe(false)
                    .header("Origin", value)
                    .is_err(),
                "{value}"
            );
        }
        for header in [
            "Referer:https://example.com/page",
            "Origin:https://example.com",
            "User-Agent:Player/1.0 (Platform; Device)",
            "Accept-Language:en-US,en;q=0.9",
        ] {
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--add-header" && pair[1] == header));
        }
        for name in [
            "Cookie",
            "Authorization",
            "Proxy-Authorization",
            "Referer:",
            " Origin",
            "User-Agent\t",
        ] {
            assert!(matches!(
                BuildYtDlpArgs::probe(false).header(name, "https://example.com"),
                Err(MediaError::InvalidArgument { kind: "yt-dlp header", value }) if value == name
            ));
        }
        for value in [
            "",
            "bad\0",
            "bad\r\n",
            "bad\t",
            "bad\u{7f}",
            &"é".repeat(1025),
        ] {
            assert!(BuildYtDlpArgs::download(false)
                .header("User-Agent", value)
                .is_err());
        }
        assert!(BuildYtDlpArgs::download(false)
            .header("User-Agent", &"é".repeat(1024))
            .is_ok());
        for name in ["Origin", "Referer"] {
            assert!(BuildYtDlpArgs::probe(false)
                .header(name, "file:///page")
                .is_err());
        }
    }

    #[test]
    fn playlist_selectors_cap_every_branch_and_keep_user_selectors_strict() {
        let url = "https://example.com/playlist";
        let best = BuildYtDlpArgs::download(true)
            .playlist_video(None)
            .unwrap()
            .build(url)
            .unwrap();
        assert!(best
            .windows(2)
            .any(|pair| pair[0] == "-f" && pair[1] == "bestvideo*+bestaudio/bestvideo*"));
        assert!(best.iter().any(|arg| arg == "--format-sort-force"));
        assert!(best
            .windows(2)
            .any(|pair| pair == ["--format-sort", "height"]));
        for height in [2160, 1440, 1080, 720, 480, 360] {
            let args = BuildYtDlpArgs::download(true)
                .playlist_video(Some(height))
                .unwrap()
                .merge_output_format(None)
                .build(url)
                .unwrap();
            let selector = args.windows(2).find(|pair| pair[0] == "-f").unwrap()[1]
                .to_str()
                .unwrap();
            let bound = format!("[height<={height}]");
            assert!(selector.split('/').all(|branch| branch.contains(&bound)));
            assert_eq!(
                selector,
                format!("bestvideo*{bound}+bestaudio/bestvideo*{bound}")
            );
            assert!(validate_format_id(selector).is_err());
            assert!(args.iter().any(|arg| arg == "--ignore-errors"));
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--merge-output-format" && pair[1] == "mp4/webm/mkv"));
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "-o" && pair[1] == PLAYLIST_TEMPLATE));
        }
        assert!(BuildYtDlpArgs::download(true)
            .playlist_video(Some(1081))
            .is_err());
        for (target, expected) in [
            (MediaContainer::Mkv, "mkv"),
            (MediaContainer::Mp4, "mp4"),
            (MediaContainer::Webm, "webm"),
        ] {
            let args = BuildYtDlpArgs::download(false)
                .merge_output_format(Some(target))
                .build(url)
                .unwrap();
            assert!(args
                .windows(2)
                .any(|pair| pair[0] == "--merge-output-format" && pair[1] == expected));
            assert!(!args.iter().any(|arg| arg == "--ignore-errors"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn strips_only_validated_verbatim_drive_paths_in_sidecar_arguments() {
        let binary = Path::new(r"\\?\C:\Program Files\ffmpeg.exe");
        let args = BuildYtDlpArgs::download(false)
            .ffmpeg_location(binary)
            .unwrap()
            .build("https://example.com/video")
            .unwrap();
        assert!(args.windows(2).any(
            |pair| pair[0] == "--ffmpeg-location" && pair[1] == r"C:\Program Files\ffmpeg.exe"
        ));
        let input = Path::new(r"\\?\C:\media\input.mp4");
        let output = Path::new(r"\\?\C:\media\output.mp4");
        let args = BuildFfmpegArgs::new()
            .local_input(input)
            .unwrap()
            .build(output, MediaContainer::Mp4)
            .unwrap();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "-i" && pair[1] == r"C:\media\input.mp4"));
        assert_eq!(args.last().unwrap(), r"C:\media\output.mp4");
        for invalid in [
            r"\\?\UNC\server\share\input.mp4",
            r"\\?\Volume{123}\input.mp4",
            r"\\?\C:relative.mp4",
            r"\\?\C:\media\..\input.mp4",
            r"\\?\C:\media\input.mp4:stream",
            r"\\?\C:\media \input.mp4",
        ] {
            assert!(sidecar_path(Path::new(invalid)).is_err(), "{invalid}");
        }
    }

    #[test]
    fn rejects_unsafe_ytdlp_arguments() {
        for flag in [
            "--exec=calc",
            "--exec",
            "--exec-before-download",
            "--batch-file",
            "-a",
            "--config-locations",
            "--config-location",
            "--alias",
            "--plugin-dirs",
            "--postprocessor-args",
            "--ppa",
            "--downloader-args",
            "--print-to-file",
        ] {
            assert!(validate_ytdlp_flag(flag).is_err(), "{flag}");
        }
        for template in [
            "$(calc).mp4",
            "-o $(calc)",
            "../outside.mp4",
            "%(title)s/../../evil.mp4",
            "clip-%(ext)s",
            "test\u{0060}name.mp4",
            "CON.mp4",
            "evil.mp4:stream",
            "bad\0.mp4",
            "\u{202E}cod.mp4",
            "--exec",
        ] {
            assert!(
                BuildYtDlpArgs::download(false)
                    .output_template(template)
                    .is_err(),
                "{template:?}"
            );
        }
        for url in [
            "file:///C:/clip.mp4",
            "smb://server/clip.mp4",
            "javascript:alert(1)",
            "-x",
        ] {
            assert!(BuildYtDlpArgs::probe(false).build(url).is_err(), "{url}");
        }
        for items in [
            "1-2 --exec calc",
            "1, 2",
            "1;2",
            "1-2-",
            "0",
            "1,,5",
            "1-3,$(calc)",
            "-1",
        ] {
            assert!(
                BuildYtDlpArgs::download(true)
                    .playlist_items(items)
                    .is_err(),
                "{items}"
            );
        }
        for format in [
            "-137",
            "137/-140",
            "best audio",
            "x\n",
            "137;140",
            "137++140",
            "a|b",
            "best[height=720]",
        ] {
            assert!(
                BuildYtDlpArgs::download(false).format(format).is_err(),
                "{format:?}"
            );
        }
        assert!(BuildYtDlpArgs::download(false)
            .subtitles(&["en.*".to_owned()])
            .is_err());
    }

    #[test]
    fn keeps_safe_ytdlp_values_discrete() {
        let url = "https://example.com/a%20b?items=[1]&lng=en%2DUS";
        for title in ["東京建築_4K_HDR", "ملف_تجريبي", "Café & Crème [4K 60fps]"] {
            let filename = format!("{title}.mp4");
            let args = BuildYtDlpArgs::download(true)
                .format("137+140")
                .unwrap()
                .playlist_items("1-3,5")
                .unwrap()
                .output_template(&filename)
                .unwrap()
                .subtitles(&["en-US".to_owned(), "ar".to_owned()])
                .unwrap()
                .build(url)
                .unwrap();
            for (flag, expected) in [
                ("-o", filename.as_str()),
                ("-f", "137+140"),
                ("--", url),
                ("--playlist-items", "1-3,5"),
                ("--sub-langs", "^en-US$,^ar$"),
            ] {
                assert!(args
                    .windows(2)
                    .any(|pair| pair[0] == flag && pair[1] == expected));
            }
            for flag in [
                "--ignore-config",
                "--no-config-locations",
                "--no-cache-dir",
                "--no-exec",
            ] {
                assert!(args.iter().any(|arg| arg == flag), "{flag}");
            }
        }
        assert!(validate_format_id("bestvideo+bestaudio/best").is_ok());
        let probe = BuildYtDlpArgs::probe(true).build(url).unwrap();
        assert!(probe.iter().any(|arg| arg == "--flat-playlist"));
        assert!(probe.iter().any(|arg| arg == "--no-cache-dir"));
        assert!(probe.iter().any(|arg| arg == "--no-exec"));
        assert!(!probe.iter().any(|arg| arg == "--no-playlist"));
    }

    #[test]
    fn rejects_unsafe_ffmpeg_inputs() {
        assert!(validate_ffmpeg_audio_filter("amovie=other.mp3").is_err());
        assert!(validate_ffmpeg_audio_filter("loudnorm=I=-16:TP=-1.5:LRA=11").is_ok());
        for flag in [
            "-filter_complex",
            "-lavfi",
            "-filter_complex_script",
            "-pre",
            "-fpre",
            "-vf",
            "-af=other",
            "-f lavfi",
            "-metadata:s:s:1-",
        ] {
            assert!(validate_ffmpeg_flag(flag).is_err(), "{flag}");
        }
        for path in [
            "concat:clip.mp4|other.mp4",
            "file:clip.mp4",
            "file:///C:/clip.mp4",
            "subfile:clip.mp4",
            "http://example.com/clip.mp4",
            "tcp:127.0.0.1:2",
            r"\\server\media\clip.mp4",
            r"\\.\C:\clip.mp4",
            "smb://server/clip.mp4",
            "../clip.mp4",
            r"clips\..\clip.mp4",
            "clips/./clip.mp4",
            "CON.mp4",
            "COM¹.mp4",
            "evil.mp4:stream",
            "clip\0.mp4",
            "\u{202E}cod.mp4",
            "-.mp4",
            "playlist.m3u8",
            "clip.ffconcat",
        ] {
            assert!(
                BuildFfmpegArgs::new().local_input(Path::new(path)).is_err(),
                "{path:?}"
            );
        }
    }

    #[test]
    fn mkv_cover_art_only_attaches_local_images() {
        for (path, mime) in [
            ("cover.PNG", "image/png"),
            ("front cover.jpeg", "image/jpeg"),
        ] {
            let mut builder = BuildFfmpegArgs::new();
            builder
                .cover_art(Path::new(path), MediaContainer::Mkv)
                .unwrap();
            let args = builder
                .build(Path::new("out.mkv"), MediaContainer::Mkv)
                .unwrap();
            let tag = format!("mimetype={mime}");
            assert!(args
                .windows(4)
                .any(|args| args == ["-attach", path, "-metadata:s:t:0", &tag]));
        }
        for path in ["../cover.jpg", "file:cover.png", "notes.txt"] {
            let mut builder = BuildFfmpegArgs::new();
            assert!(builder
                .cover_art(Path::new(path), MediaContainer::Mkv)
                .is_err());
        }
    }

    #[test]
    fn ffmpeg_uses_fixed_demuxer_filter_and_muxer() {
        let filename = "Café & Crème [4K 60fps].mp4";
        let args = BuildFfmpegArgs::new()
            .local_input(Path::new(filename))
            .unwrap()
            .normalize_audio()
            .build(Path::new("東京建築_4K_HDR.mkv"), MediaContainer::Mkv)
            .unwrap();
        assert!(args
            .windows(4)
            .any(|pair| pair == ["-f", "mov", "-i", filename]));
        assert!(args.windows(2).any(|pair| pair == ["-af", LOUDNORM_FILTER]));
        assert_eq!(
            args[args.len() - 4..],
            ["-f", "matroska", "--", "東京建築_4K_HDR.mkv"]
        );
        #[cfg(windows)]
        assert!(validate_local_path(Path::new(r"\\?\C:\Downloads\ملف_تجريبي.mp4")).is_ok());
    }

    #[test]
    fn download_emits_retry_concurrency_and_single_video_stream_progress_flags() {
        for flag in ["--retries", "--fragment-retries", "--concurrent-fragments"] {
            validate_ytdlp_flag(flag).unwrap();
        }
        for playlist in [false, true] {
            let mut builder = BuildYtDlpArgs::download(playlist)
                .retries(10)
                .fragment_retries(10)
                .concurrent_fragments(4);
            if !playlist {
                builder = builder.track_stream_progress();
            }
            let args = builder
                .build("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
                .unwrap();
            for (flag, value) in [
                ("--retries", "10"),
                ("--fragment-retries", "10"),
                ("--concurrent-fragments", "4"),
            ] {
                assert!(
                    args.windows(2)
                        .any(|pair| pair[0] == flag && pair[1] == value),
                    "missing {flag} {value} for playlist={playlist}"
                );
            }
            let template = args
                .windows(2)
                .find(|pair| pair[0] == "--progress-template")
                .unwrap()[1]
                .to_str()
                .unwrap();
            if playlist {
                assert!(template.ends_with("|%(autonumber)s|%(info.n_entries)s|%(info.format_id)s"));
            } else {
                assert!(template.ends_with("|1|1|%(info.format_id)s"));
            }
        }
    }

    #[test]
    fn default_user_agent_is_skipped_for_youtube_hosts_only() {
        let empty = HashMap::new();
        for yt_url in [
            "https://youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc",
            "https://music.youtube.com/watch?v=abc",
            "https://m.youtube.com/watch?v=abc",
            "https://youtu.be/abc",
            "https://WWW.YOUTUBE.COM./watch?v=abc",
        ] {
            let headers = ensure_default_user_agent_for_url(yt_url, &empty);
            assert!(
                !headers
                    .keys()
                    .any(|name| name.eq_ignore_ascii_case("user-agent")),
                "should not inject default UA for {yt_url}"
            );
        }

        let custom = HashMap::from([
            ("uSeR-aGeNt".into(), "CustomUA/1.0".into()),
            ("Accept-Language".into(), "en".into()),
        ]);
        assert_eq!(
            ensure_default_user_agent_for_url("https://www.youtube.com/watch?v=abc", &custom),
            HashMap::from([("Accept-Language".into(), "en".into())])
        );

        for other_url in [
            "https://example.com/video",
            "https://notyoutube.com/watch?v=abc",
            "https://youtube.com.evil.example/watch?v=abc",
        ] {
            let headers = ensure_default_user_agent_for_url(other_url, &empty);
            assert!(
                headers
                    .get("User-Agent")
                    .is_some_and(|ua| ua.contains("Chrome/131")),
                "should inject default UA for {other_url}"
            );
        }
    }

    #[test]
    fn without_cookies_strips_cookie_args_and_classifies_youtube_reload_errors() {
        let builder = BuildYtDlpArgs::probe(false)
            .cookies_from_browser("chrome")
            .unwrap();
        assert!(builder.has_cookie_args());
        let stripped = builder.without_cookies();
        assert!(!stripped.has_cookie_args());
        let args = stripped
            .build("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .unwrap();
        assert!(!args.iter().any(|a| a == "--cookies-from-browser"));
        assert!(!args.iter().any(|a| a == "chrome"));
        assert!(args.iter().any(|a| a == "--no-cookies"));

        for stderr in [
            "ERROR: [youtube] abc: The page needs to be reloaded.",
            "ERROR: [youtube] abc: Sign in to confirm you’re not a bot",
            "ERROR: YouTube cookies are no longer valid",
        ] {
            assert!(is_youtube_cookie_reload_stderr(stderr), "{stderr}");
        }
        assert!(!is_youtube_cookie_reload_stderr(
            "ERROR: HTTP Error 404: Not Found"
        ));
    }
}
