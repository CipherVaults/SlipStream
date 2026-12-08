use crate::{
    checksum_discovery::url_filename,
    rss::{self, FeedHttpClient},
};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};
use futures_util::{stream, StreamExt};
use quick_xml::events::BytesStart;
use reqwest::header::CONTENT_TYPE;
use slipstream_engine::{folder, hub};
use slipstream_protocol::{
    safe_join_under, sanitize_filename, validate_safe_filename_component, AddHttpDownloadRequest,
    AddMediaDownloadRequest, BrowserHandoff, BrowserLink, ScopedCookie, SiteGrabItem,
    SiteGrabRequest, SiteGrabResult,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::LazyLock,
    time::Duration,
};
use tokio::time::{timeout_at, Instant};
use url::Url;

const MAX_PAGES: usize = 25;
const MAX_ITEMS: usize = 500;
const MAX_PAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_LINKS_PER_PAGE: usize = 10_000;

struct ExtractedLink {
    raw: String,
    kind: &'static str,
    explicit_download: bool,
    download_name: Option<String>,
}

fn file_extension(name: &str) -> Option<String> {
    let (_, ext) = name.rsplit_once('.')?;
    let ext = ext.trim().to_ascii_lowercase();
    (!ext.is_empty()).then_some(ext)
}

fn is_script_or_page_ext(ext: &str) -> bool {
    matches!(
        ext,
        "html" | "htm" | "xhtml" | "php" | "asp" | "aspx" | "jsp" | "do" | "cgi"
    )
}

fn query_download_filename(url: &Url) -> Option<String> {
    for (key, value) in url.query_pairs() {
        let key = key.trim().to_ascii_lowercase();
        if !matches!(
            key.as_str(),
            "file" | "filename" | "name" | "download" | "f"
        ) {
            continue;
        }
        let candidate = value
            .trim()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .trim();
        if candidate.is_empty() {
            continue;
        }
        let Ok(sanitized) = sanitize_filename(candidate) else {
            continue;
        };
        if let Some(ext) = file_extension(&sanitized) {
            if !is_script_or_page_ext(&ext) {
                return Some(sanitized);
            }
        }
    }
    None
}

fn resolve_item_filename(
    url: &Url,
    explicit_download: bool,
    download_name: Option<&str>,
) -> Option<String> {
    if let Some(name) = download_name.and_then(|raw| sanitize_filename(raw.trim()).ok()) {
        return Some(name);
    }
    let path_name = url_filename(url);
    let path_ext = path_name.as_deref().and_then(file_extension);
    let needs_query_check = path_name.is_none()
        || path_ext
            .as_deref()
            .is_none_or(|ext| matches!(ext, "php" | "aspx" | "jsp" | "do" | "asp" | "cgi"));
    if needs_query_check {
        if let Some(query_name) = query_download_filename(url) {
            return Some(query_name);
        }
    }
    if path_name.is_some() {
        return path_name;
    }
    explicit_download.then(|| "download".to_owned())
}

pub async fn grab_site(
    client: &FeedHttpClient,
    req: &SiteGrabRequest,
    allow_loopback: bool,
) -> Result<SiteGrabResult, String> {
    let deadline = Instant::now() + Duration::from_secs(45);
    let hf_token = std::env::var("HF_TOKEN")
        .ok()
        .filter(|token| !token.is_empty());
    if let Some(package) = timeout_at(deadline, hub::resolve(&req.url, hf_token.as_deref()))
        .await
        .map_err(|_| "Page scan timed out".to_owned())??
    {
        return Ok(package_result(package, req));
    }
    crawl(client, req, allow_loopback, deadline).await
}

async fn crawl(
    client: &FeedHttpClient,
    req: &SiteGrabRequest,
    allow_loopback: bool,
    deadline: Instant,
) -> Result<SiteGrabResult, String> {
    let mut root = rss::checked_url(&req.url, allow_loopback)?;
    root.set_fragment(None);
    let root_for_origin = root.clone();
    let mut origin = req.same_origin_only.then(|| root.origin());
    let depth_limit = req.max_depth.min(10);
    let extensions: HashSet<_> = req
        .extensions
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect();
    let mut queued = HashSet::from([root.clone()]);
    let mut visited = HashSet::new();
    let mut items_seen = HashSet::new();
    let mut pages = VecDeque::from([(root, 0)]);
    let mut page_limit_reached = false;
    let mut result = SiteGrabResult {
        scanned_pages: 0,
        items: Vec::new(),
        truncated: false,
    };
    let passes_filters = |url: &Url, filename: &str| {
        let matches = |pattern: &str| {
            rss::wildcard_matches(pattern, filename) || rss::wildcard_matches(pattern, url.as_str())
        };
        (extensions.is_empty()
            || file_extension(filename).is_some_and(|ext| extensions.contains(&ext)))
            && (req.include_pattern.trim().is_empty() || matches(&req.include_pattern))
            && (req.exclude_pattern.trim().is_empty() || !matches(&req.exclude_pattern))
    };

    while let Some((url, depth)) = pages.pop_front() {
        if visited.contains(&url) {
            continue;
        }
        let page = timeout_at(
            deadline,
            rss::open_response_with_policy(
                client,
                url.as_str(),
                allow_loopback,
                usize::MAX,
                |candidate| {
                    if depth == 0 && req.same_origin_only {
                        rss::is_www_equivalent_origin(&root_for_origin, candidate)
                    } else {
                        origin
                            .as_ref()
                            .is_none_or(|expected| *expected == candidate.origin())
                    }
                },
            ),
        )
        .await;
        let response = match page {
            Ok(Ok(response)) => response,
            Ok(Err(error)) if depth == 0 => return Err(error),
            Ok(Err(_)) => continue,
            Err(_) if depth == 0 => return Err("Page scan timed out".into()),
            Err(_) => {
                result.truncated = true;
                break;
            }
        };
        let mut base = response.url().clone();
        base.set_fragment(None);
        let mime = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|raw| raw.to_str().ok())
            .map(|raw| {
                raw.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase()
            });
        if mime
            .as_deref()
            .is_some_and(|mime| !matches!(mime, "text/html" | "application/xhtml+xml"))
        {
            let filename =
                resolve_item_filename(&base, true, None).unwrap_or_else(|| "download".into());
            if passes_filters(&base, &filename) && items_seen.insert(base.clone()) {
                result.items.push(SiteGrabItem {
                    kind: if is_stream_manifest(&base, mime.as_deref()) {
                        "stream"
                    } else {
                        "file"
                    }
                    .into(),
                    url: base.into(),
                    filename,
                    source_page: url.into(),
                    size_bytes: response.content_length(),
                    ..Default::default()
                });
                if result.items.len() == MAX_ITEMS {
                    result.truncated = true;
                    break;
                }
            }
            continue;
        }
        let html = match timeout_at(deadline, rss::read_response(response, MAX_PAGE_BYTES)).await {
            Ok(Ok(html)) => html,
            Ok(Err(error)) if depth == 0 => return Err(error),
            Ok(Err(_)) => continue,
            Err(_) if depth == 0 => return Err("Page scan timed out".into()),
            Err(_) => {
                result.truncated = true;
                break;
            }
        };
        if depth == 0 {
            let options = folder::CrawlOptions {
                max_depth: req.max_depth,
                extensions: req.extensions.clone(),
                ..Default::default()
            };
            match timeout_at(
                deadline,
                folder::crawl_from_page(&base, &html, &options, allow_loopback),
            )
            .await
            {
                Ok(Ok(Some(package))) => return Ok(package_result(package, req)),
                Ok(Err(error)) => return Err(error),
                Err(_) => result.truncated = true,
                Ok(Ok(None)) => {}
            }
            if req.same_origin_only {
                origin = Some(base.origin());
                queued.insert(base.clone());
            }
        }
        if !visited.insert(base.clone()) {
            continue;
        }
        result.scanned_pages += 1;
        let mut candidates = Vec::new();
        for extracted in links(&String::from_utf8_lossy(&html)) {
            if extracted.raw.chars().any(char::is_control) {
                continue;
            }
            let raw = decode_wrapped(extracted.raw.trim());
            let Some(mut url) = base
                .join(raw.as_deref().unwrap_or(extracted.raw.trim()))
                .ok()
                .and_then(|url| rss::checked_url(url.as_str(), allow_loopback).ok())
            else {
                continue;
            };
            url.set_fragment(None);
            if origin
                .as_ref()
                .is_some_and(|origin| *origin != url.origin())
            {
                continue;
            }
            let filename = resolve_item_filename(
                &url,
                extracted.explicit_download,
                (base.origin() == url.origin())
                    .then_some(extracted.download_name.as_deref())
                    .flatten(),
            );
            let ext = filename.as_deref().and_then(file_extension);
            let stream = is_stream_manifest(&url, None);
            let page_link = !extracted.explicit_download
                && !stream
                && (extracted.kind == "frame"
                    || (extracted.kind == "link"
                        && ext.as_deref().is_none_or(|ext| {
                            matches!(
                                ext,
                                "html" | "htm" | "xhtml" | "php" | "asp" | "aspx" | "jsp"
                            )
                        })));
            if page_link && depth < depth_limit && !queued.contains(&url) {
                if queued.len() >= MAX_PAGES {
                    page_limit_reached = true;
                } else if queued.insert(url.clone()) {
                    pages.push_back((url.clone(), depth + 1));
                }
            }
            let Some(filename) = filename else { continue };
            if !passes_filters(&url, &filename) || !items_seen.insert(url.clone()) {
                continue;
            }
            candidates.push((
                url,
                filename,
                if page_link {
                    "web page"
                } else if stream {
                    "stream"
                } else {
                    extracted.kind
                }
                .to_owned(),
            ));
        }
        let checked = stream::iter(candidates)
            .map(|(url, filename, kind)| async move {
                rss::check_http_host(&url, allow_loopback).await.ok()?;
                Some((url, filename, kind))
            })
            .buffered(16)
            .filter_map(std::future::ready);
        let source_page: String = base.into();
        tokio::pin!(checked);
        loop {
            match timeout_at(deadline, checked.next()).await {
                Ok(Some((url, filename, kind))) => result.items.push(SiteGrabItem {
                    url: url.into(),
                    filename,
                    kind,
                    source_page: source_page.clone(),
                    ..Default::default()
                }),
                Ok(None) => break,
                Err(_) => {
                    result.truncated = true;
                    break;
                }
            }
            if result.items.len() == MAX_ITEMS {
                result.truncated = true;
                break;
            }
        }
        if result.truncated {
            break;
        }
    }
    result.truncated |= page_limit_reached;
    assign_packages(&mut result.items);
    Ok(result)
}

fn is_stream_manifest(url: &Url, mime: Option<&str>) -> bool {
    matches!(file_extension(url.path()).as_deref(), Some("mpd" | "m3u8"))
        || matches!(
            mime,
            Some(
                "application/dash+xml"
                    | "application/vnd.apple.mpegurl"
                    | "application/x-mpegurl"
                    | "application/mpegurl"
                    | "audio/mpegurl"
                    | "audio/x-mpegurl"
            )
        )
}

fn unescape_attr(value: &[u8]) -> Option<String> {
    let raw = std::str::from_utf8(value).ok()?;
    Some(
        quick_xml::escape::unescape(raw)
            .map_or_else(|_| raw.to_owned(), |value| value.into_owned()),
    )
}

fn parse_srcset_urls(raw: &str) -> Vec<String> {
    fn space(ch: char) -> bool {
        matches!(ch, '\t' | '\n' | '\x0c' | '\r' | ' ')
    }

    let mut urls = Vec::new();
    let mut remaining = raw;
    loop {
        remaining = remaining.trim_start_matches(|ch| space(ch) || ch == ',');
        if remaining.is_empty() {
            break;
        }
        let end = remaining.find(space).unwrap_or(remaining.len());
        let (url, tail) = remaining.split_at(end);
        remaining = tail;
        if url.ends_with(',') {
            urls.push(url.trim_end_matches(',').to_owned());
            continue;
        }

        let mut in_parens = false;
        let end = remaining
            .find(|ch| match ch {
                '(' => {
                    in_parens = true;
                    false
                }
                ')' => {
                    in_parens = false;
                    false
                }
                ',' => !in_parens,
                _ => false,
            })
            .unwrap_or(remaining.len());
        let (descriptors, tail) = remaining.split_at(end);
        remaining = tail.strip_prefix(',').unwrap_or(tail);
        let (mut width, mut height, mut density) = (false, false, false);
        let valid = descriptors.split(space).filter(|s| !s.is_empty()).all(|s| {
            let positive_integer = |number: &str| {
                number.bytes().all(|byte| byte.is_ascii_digit())
                    && number.bytes().any(|byte| byte != b'0')
            };
            if let Some(number) = s.strip_suffix('w') {
                if !width && !density && positive_integer(number) {
                    width = true;
                    return true;
                }
            } else if let Some(number) = s.strip_suffix('h') {
                if !height && !density && positive_integer(number) {
                    height = true;
                    return true;
                }
            } else if let Some(number) = s.strip_suffix('x') {
                let mantissa = number.split(['e', 'E']).next().unwrap_or_default();
                if !width
                    && !height
                    && !density
                    && !number.starts_with('+')
                    && !mantissa.ends_with('.')
                    && number
                        .parse::<f64>()
                        .is_ok_and(|n| n.is_finite() && n >= 0.0)
                {
                    density = true;
                    return true;
                }
            }
            false
        });
        if valid && (!height || width) {
            urls.push(url.to_owned());
        }
    }
    urls
}

fn links(mut html: &str) -> Vec<ExtractedLink> {
    let mut result = Vec::new();
    while result.len() < MAX_LINKS_PER_PAGE {
        let Some((_, rest)) = html.split_once('<') else {
            break;
        };
        if let Some(comment) = rest.strip_prefix("!--") {
            let Some((_, tail)) = comment.split_once("-->") else {
                break;
            };
            html = tail;
            continue;
        }
        if !rest
            .as_bytes()
            .first()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || matches!(ch, b'!' | b'?'))
        {
            html = rest;
            continue;
        }
        let mut quote = None;
        let Some(end) = rest.bytes().position(|ch| {
            match quote {
                Some(mark) if mark == ch => quote = None,
                None if matches!(ch, b'\'' | b'"') => quote = Some(ch),
                None if ch == b'>' => return true,
                _ => {}
            }
            false
        }) else {
            break;
        };
        let tag = &rest[..end];
        html = &rest[end + 1..];
        let name_len = tag
            .find(|ch: char| ch.is_ascii_whitespace() || ch == '/')
            .unwrap_or(tag.len());
        let name = tag[..name_len].to_ascii_lowercase();
        let (url_attrs, srcset_attrs, kind): (&[&[u8]], &[&[u8]], &'static str) =
            match name.as_str() {
                "a" => (&[b"href", b"data-href", b"data-url"], &[], "link"),
                "img" => (
                    &[b"src", b"data-src", b"data-original"],
                    &[b"srcset", b"data-srcset"],
                    "image",
                ),
                "source" => (&[b"src", b"data-src"], &[b"srcset"], "source"),
                "video" => (&[b"src", b"data-src", b"poster"], &[], "video"),
                "audio" => (&[b"src", b"data-src"], &[], "audio"),
                "iframe" => (&[b"src", b"data-src"], &[], "frame"),
                "embed" => (&[b"src"], &[], "embed"),
                "object" => (&[b"data"], &[], "object"),
                "script" | "style" | "textarea" | "title" => {
                    let closing = format!("</{name}");
                    let Some(end) = html
                        .as_bytes()
                        .windows(closing.len())
                        .position(|candidate| candidate.eq_ignore_ascii_case(closing.as_bytes()))
                    else {
                        break;
                    };
                    html = &html[end + 1..];
                    continue;
                }
                _ => continue,
            };
        let tag = BytesStart::from_content(tag, name_len);
        let attrs: Vec<_> = tag.html_attributes().flatten().collect();
        let mut explicit_download = false;
        let mut download_name = None;
        if name == "a" {
            for attr in &attrs {
                if attr.key.as_ref().eq_ignore_ascii_case(b"download") {
                    explicit_download = true;
                    if let Some(val) = unescape_attr(&attr.value) {
                        let trimmed = val.trim();
                        if !trimmed.is_empty() {
                            download_name = Some(trimmed.to_owned());
                        }
                    }
                    break;
                }
            }
        }
        for attr in &attrs {
            if result.len() >= MAX_LINKS_PER_PAGE {
                break;
            }
            let key = attr.key.as_ref();
            if url_attrs
                .iter()
                .any(|target| key.eq_ignore_ascii_case(target))
            {
                if let Some(value) = unescape_attr(&attr.value) {
                    if !value.trim().is_empty() {
                        result.push(ExtractedLink {
                            raw: value,
                            kind,
                            explicit_download,
                            download_name: download_name.clone(),
                        });
                    }
                }
            } else if srcset_attrs
                .iter()
                .any(|target| key.eq_ignore_ascii_case(target))
            {
                if let Some(value) = unescape_attr(&attr.value) {
                    for candidate in parse_srcset_urls(&value) {
                        if result.len() >= MAX_LINKS_PER_PAGE {
                            break;
                        }
                        result.push(ExtractedLink {
                            raw: candidate,
                            kind,
                            explicit_download: false,
                            download_name: None,
                        });
                    }
                }
            }
        }
    }
    result
}

fn package_result(package: folder::FilePackage, req: &SiteGrabRequest) -> SiteGrabResult {
    let matches = |pattern: &str, name: &str, url: &str| {
        rss::wildcard_matches(pattern, name) || rss::wildcard_matches(pattern, url)
    };
    let extensions: HashSet<_> = req
        .extensions
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect();
    let items = package
        .files
        .into_iter()
        .filter_map(|file| {
            let filename = file.relative_path.rsplit('/').next()?.to_owned();
            if !extensions.is_empty()
                && !file_extension(&filename).is_some_and(|ext| extensions.contains(&ext))
                || !req.include_pattern.trim().is_empty()
                    && !matches(&req.include_pattern, &filename, &file.url)
                || !req.exclude_pattern.trim().is_empty()
                    && matches(&req.exclude_pattern, &filename, &file.url)
            {
                return None;
            }
            Some(SiteGrabItem {
                url: file.url,
                filename,
                kind: "file".into(),
                source_page: req.url.clone(),
                package: package.name.clone(),
                relative_path: file.relative_path,
                size_bytes: file.size_bytes,
                sha256: file.sha256,
            })
        })
        .collect();
    SiteGrabResult {
        scanned_pages: package.scanned_pages,
        items,
        truncated: package.truncated,
    }
}

static VOLUME: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?i)^(.+?)(?:[.]part[0-9]+[.]rar|([.]7z)[.][0-9]{3,}|[.]r[0-9]{2,})$")
        .expect("valid volume filename pattern")
});

fn volume(filename: &str) -> Option<(String, String)> {
    let fields = VOLUME.captures(filename)?;
    let name = fields.get(1)?.as_str();
    let format = if fields.get(2).is_some() { "7z" } else { "rar" };
    Some((name.to_owned(), format.into()))
}

pub(crate) fn assign_packages(items: &mut [SiteGrabItem]) {
    for item in items {
        if !item.package.is_empty() {
            continue;
        }
        let host = Url::parse(&item.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned));
        item.package = match (volume(&item.filename), host) {
            (Some((name, format)), Some(host)) => {
                format!("{}.{format} · {host}", name.to_ascii_lowercase())
            }
            _ if !item.source_page.is_empty() => item.source_page.clone(),
            _ => "Various files".into(),
        };
    }
}

fn decode_wrapped(raw: &str) -> Option<String> {
    // Existing wrapped links require these exact wire spellings.
    const PREFIX_SUFFIX_SCHEME: &str = "thun\x64er";
    const BRACKETED_SCHEME: &str = "flash\x67et";
    const BARE_SCHEME: &str = "q\x71dl";
    const BRACKET_MARKER: &str = "[FLASH\x47ET]";

    let (scheme, encoded) = raw.split_once("://")?;
    if encoded.len() > 16_384 {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    if !matches!(
        scheme.as_str(),
        PREFIX_SUFFIX_SCHEME | BRACKETED_SCHEME | BARE_SCHEME
    ) {
        return None;
    }
    let encoded = if scheme == BRACKETED_SCHEME {
        encoded.split('&').next()?
    } else {
        encoded
    };
    let bytes = STANDARD
        .decode(encoded)
        .or_else(|_| STANDARD_NO_PAD.decode(encoded))
        .ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let value = match scheme.as_str() {
        PREFIX_SUFFIX_SCHEME => text.strip_prefix("AA")?.strip_suffix("ZZ")?,
        BRACKETED_SCHEME => text
            .strip_prefix(BRACKET_MARKER)?
            .strip_suffix(BRACKET_MARKER)?,
        _ => &text,
    };
    let url = rss::checked_url(value, false).ok()?;
    Some(url.into())
}

fn canonical(raw: &str, allow_loopback: bool) -> Option<Url> {
    let decoded = decode_wrapped(raw);
    let mut url = rss::checked_url(decoded.as_deref().unwrap_or(raw), allow_loopback).ok()?;
    url.set_fragment(None);
    (url.as_str().len() <= 8192).then_some(url)
}

#[derive(Clone)]
pub(crate) struct GrabLink {
    pub item: SiteGrabItem,
    pub browser: BrowserHandoff,
}

impl GrabLink {
    pub(crate) fn new(raw: &str, referrer: Option<&str>, allow_loopback: bool) -> Option<Self> {
        let url = canonical(raw, allow_loopback)?;
        let page = referrer
            .and_then(|raw| canonical(raw, allow_loopback))
            .filter(|page| page.scheme() != "https" || url.scheme() == "https");
        Some(Self {
            item: SiteGrabItem {
                filename: resolve_item_filename(&url, true, None)?,
                url: url.into(),
                source_page: page.map_or_else(String::new, String::from),
                kind: "Not looked up".into(),
                ..Default::default()
            },
            browser: BrowserHandoff::default(),
        })
    }
}

pub(crate) fn browser_links(
    links: Vec<BrowserLink>,
    allow_loopback: bool,
) -> Result<Vec<GrabLink>, String> {
    if links.is_empty() || links.len() > MAX_ITEMS {
        return Err("Invalid browser link count".into());
    }
    links
        .into_iter()
        .map(|link| {
            let mut entry = GrabLink::new(&link.url, link.referrer.as_deref(), allow_loopback)
                .ok_or("Invalid browser link")?;
            entry.browser = link.browser;
            if !entry.browser.private_window {
                let name = &entry.item.filename;
                entry.item.kind =
                    if file_extension(name).is_none_or(|ext| is_script_or_page_ext(&ext)) {
                        "Not looked up".into()
                    } else if file_extension(name).is_some_and(|ext| {
                        matches!(
                            ext.as_str(),
                            "jpg"
                                | "jpeg"
                                | "png"
                                | "gif"
                                | "webp"
                                | "avif"
                                | "svg"
                                | "bmp"
                                | "ico"
                                | "tiff"
                        )
                    }) {
                        "image".into()
                    } else {
                        "file".into()
                    };
            }
            Ok(entry)
        })
        .collect()
}

pub(crate) fn pasted_links(source: &str) -> Vec<GrabLink> {
    if source.lines().count() > 1 || decode_wrapped(source).is_some() {
        return import_links(source, false);
    }
    Vec::new()
}

pub(crate) fn import_links(text: &str, allow_loopback: bool) -> Vec<GrabLink> {
    #[derive(Default)]
    struct Block<'a> {
        url: Option<&'a str>,
        referrer: Option<&'a str>,
        cookie: Option<&'a str>,
        name: Option<&'a str>,
    }
    let mut block: Option<Block<'_>> = None;
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |block: Block<'_>| {
        let Some(mut link) = block
            .url
            .and_then(|url| GrabLink::new(url, block.referrer, allow_loopback))
        else {
            return;
        };
        if !seen.insert(link.item.url.clone()) {
            return;
        }
        if let Some(name) = block
            .name
            .filter(|name| validate_safe_filename_component(name).is_ok())
        {
            link.item.filename = name.into();
        }
        if let Some(cookie) = block.cookie.filter(|value| {
            value.len() <= 8192
                && !value.is_empty()
                && value.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
        }) {
            if !link.item.url.starts_with("http://")
                || !block
                    .referrer
                    .is_some_and(|url| url.starts_with("https://"))
            {
                link.browser.cookies.push(ScopedCookie {
                    url: link.item.url.clone(),
                    value: cookie.into(),
                });
            }
        }
        result.push(link);
    };
    for line in text.trim_start_matches('\u{feff}').lines().take(50_000) {
        let line = line.trim();
        match line {
            "<" => block = Some(Block::default()),
            ">" => {
                if let Some(block) = block.take() {
                    add(block);
                }
            }
            "" => {}
            _ if line.starts_with('#') => {}
            _ => {
                if let Some(block) = block.as_mut() {
                    if let Some((field, value)) = line.split_once(':') {
                        match field.to_ascii_lowercase().as_str() {
                            "referer" | "referrer" => block.referrer = Some(value.trim()),
                            "cookie" | "cookies" => block.cookie = Some(value.trim()),
                            "filename" => block.name = Some(value.trim()),
                            "url" if block.url.is_none() => block.url = Some(value.trim()),
                            _ if block.url.is_none()
                                && canonical(line, allow_loopback).is_some() =>
                            {
                                block.url = Some(line)
                            }
                            _ => {}
                        }
                    }
                } else {
                    add(Block {
                        url: Some(line),
                        ..Default::default()
                    });
                }
            }
        }
    }
    result.truncate(MAX_ITEMS);
    result
}

#[derive(Default)]
pub(crate) struct GrabberInbox {
    links: HashMap<String, GrabLink>,
    order: Vec<String>,
}

impl GrabberInbox {
    fn insert(&mut self, links: Vec<GrabLink>) {
        let mut links = links;
        let mut items = links
            .iter()
            .map(|link| link.item.clone())
            .collect::<Vec<_>>();
        assign_packages(&mut items);
        for (link, item) in links.iter_mut().zip(items) {
            link.item.package = item.package;
        }
        for link in links {
            let key = link.item.url.clone();
            if self.links.contains_key(&key) || self.links.len() >= 10_000 {
                continue;
            }
            self.order.push(key.clone());
            self.links.insert(key, link);
        }
    }

    fn rows(&self) -> Vec<SiteGrabItem> {
        self.order
            .iter()
            .filter_map(|key| self.links.get(key).map(|entry| entry.item.clone()))
            .collect()
    }

    fn remove(&mut self, url: &str) {
        self.links.remove(url);
        self.order.retain(|key| key != url);
    }
}

pub(crate) fn filtered(
    items: Vec<SiteGrabItem>,
    existing: &HashSet<String>,
    hide_pages: bool,
    hide_images: bool,
) -> Vec<SiteGrabItem> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter_map(|mut item| {
            if hide_pages && item.kind == "web page"
                || hide_images && item.kind == "image"
                || !seen.insert(item.url.clone())
            {
                return None;
            }
            if existing.contains(&item.url) {
                item.kind = "Already in list".into();
            }
            Some(item)
        })
        .collect()
}

const MAX_TEXT_IMPORT_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn read_batch_file(path: &Path) -> Result<String, String> {
    use std::io::{self, Read};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    let result = (|| {
        let absolute = std::path::absolute(path)?;
        let clean = crate::paths::local_drive_path(&absolute)?;
        let parent = clean.parent().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Select a local text file.")
        })?;
        crate::paths::validate_existing_ancestors(parent)?;
        let link_meta = std::fs::symlink_metadata(&clean)?;
        if !link_meta.is_file() || link_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Select a regular local text file.",
            ));
        }
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&clean)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Select a regular local text file.",
            ));
        }
        if metadata.len() > MAX_TEXT_IMPORT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The import limit is 2 MiB.",
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        (&mut file)
            .take(MAX_TEXT_IMPORT_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_TEXT_IMPORT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "The import limit is 2 MiB.",
            ));
        }
        let text = if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
            let little_endian = bytes[0] == 0xFF;
            let (chunks, remainder) = bytes[2..].as_chunks::<2>();
            if !remainder.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Incomplete UTF-16 text.",
                ));
            }
            let decode = if little_endian {
                u16::from_le_bytes
            } else {
                u16::from_be_bytes
            };
            let units: Vec<_> = chunks.iter().copied().map(decode).collect();
            String::from_utf16(&units).map_err(io::Error::other)?
        } else {
            String::from_utf8(bytes).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "Use UTF-8 or UTF-16 text.")
            })?
        };
        Ok(text.trim_start_matches('\u{feff}').to_owned())
    })();
    result.map_err(|error: io::Error| format!("Could not import URLs: {error}"))
}

pub(crate) fn hf_authorization(url: &Url) -> Option<reqwest::header::HeaderValue> {
    if url.origin().ascii_serialization() != "https://huggingface.co"
        || !url.path().split('/').any(|part| part == "resolve")
    {
        return None;
    }
    let token = std::env::var("HF_TOKEN").ok()?;
    if token.is_empty()
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        return None;
    }
    let mut value = reqwest::header::HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

impl crate::AppState {
    pub(crate) fn receive_grabber_links(&self, links: Vec<GrabLink>) {
        if links.is_empty() {
            return;
        }
        self.grabber_inbox.lock().unwrap().insert(links);
        self.ui.emit_grabber_changed();
    }

    pub(crate) fn grabber_rows(&self) -> Vec<SiteGrabItem> {
        self.grabber_inbox.lock().unwrap().rows()
    }

    pub(crate) async fn queue_grabber_item(&self, item: SiteGrabItem) -> Result<String, String> {
        if !self
            .engine
            .existing_download_urls([item.url.as_str()])
            .is_empty()
        {
            return Err("Already in list.".into());
        }
        let browser = self
            .grabber_inbox
            .lock()
            .unwrap()
            .links
            .get(&item.url)
            .map(|link| link.browser.clone())
            .unwrap_or_default();
        let file_path = if item.relative_path.is_empty() {
            &item.filename
        } else {
            &item.relative_path
        };
        let base = self.settings().default_download_dir;
        let relative =
            safe_join_under(Path::new(&base), file_path).map_err(|err| err.to_string())?;
        let save_dir = relative.parent().and_then(Path::to_str).map(str::to_owned);
        let referrer = (!item.source_page.is_empty() && item.url != item.source_page)
            .then_some(item.source_page);
        let url = item.url;
        if item.kind == "stream" || Url::parse(&url).is_ok_and(|url| is_stream_manifest(&url, None))
        {
            let id = self
                .add_media_download(AddMediaDownloadRequest {
                    url: url.clone(),
                    save_dir,
                    headers: referrer
                        .into_iter()
                        .map(|source| ("Referer".into(), source))
                        .collect(),
                    ..Default::default()
                })
                .await?;
            self.grabber_inbox.lock().unwrap().remove(&url);
            return Ok(id);
        }
        let id = self
            .add_http_download(AddHttpDownloadRequest {
                url: url.clone(),
                browser,
                filename: Some(item.filename),
                save_dir,
                referrer,
                expected_size_bytes: item.size_bytes,
                expected_sha256: item.sha256,
                ..Default::default()
            })
            .await?;
        self.grabber_inbox.lock().unwrap().remove(&url);
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rss::tests::serve_routes;

    #[test]
    fn groups_archive_volumes_by_host_and_ordinary_files_by_page() {
        let mut items: Vec<_> = [
            (
                "https://x.example.org/archive.part1.rar",
                "https://example.org/one",
            ),
            (
                "https://x.example.org/archive.part2.rar",
                "https://example.org/two",
            ),
            ("https://y.example.org/archive.part3.rar", ""),
            ("https://x.example.org/build.7z.001", ""),
            ("https://x.example.org/build.7z.002", ""),
            ("https://x.example.org/old.r00", ""),
            ("https://x.example.org/old.r01", ""),
            ("https://x.example.org/other.zip", "https://example.org/one"),
            ("https://y.example.org/file.zip", "https://example.org/one"),
            ("https://x.example.org/loose.zip", ""),
        ]
        .into_iter()
        .map(|(url, page)| GrabLink::new(url, Some(page), false).unwrap().item)
        .collect();
        assign_packages(&mut items);
        assert_eq!(items[0].package, items[1].package);
        assert_ne!(items[1].package, items[2].package);
        assert_eq!(items[3].package, items[4].package);
        assert_eq!(items[5].package, items[6].package);
        assert_eq!(items[7].package, items[8].package);
        assert_eq!(items[9].package, "Various files");
    }

    #[test]
    fn imports_wrappers_and_ef2_fields_without_path_traversal() {
        let original = "https://example.org/asset.zip";
        let bracketed = "https://example.org/bracketed.zip";
        let bare = "https://example.org/bare.zip";
        let text = format!(
            "thun\x64er://{}\nflash\x67et://{}&fixture\nq\x71dl://{}\n{original}#fragment\n\
            <\nhttps://example.org/export.bin\nreferer: https://example.org/page\ncookie: sid=abc\nfilename: Readme.zip\n>\n\
            <\nhttps://example.org/second.bin\nfilename: ../escape.zip\n>\n\
            <\nhttps://example.org/third.bin\nfilename: C:\\escape.zip\n>\n\
            <\nhttps://example.org/fourth.bin\nfilename: NUL.zip\n>\n",
            STANDARD.encode(format!("AA{original}ZZ")),
            STANDARD.encode(format!("[FLASH\x47ET]{bracketed}[FLASH\x47ET]")),
            STANDARD.encode(bare),
        );
        let resolved = import_links(&text, false);
        assert_eq!(resolved.len(), 7);
        assert_eq!(resolved[0].item.url, original);
        assert_eq!(resolved[1].item.url, bracketed);
        assert_eq!(resolved[2].item.url, bare);
        let ef2 = &resolved[3];
        assert_eq!(ef2.item.source_page, "https://example.org/page");
        assert_eq!(ef2.item.filename, "Readme.zip");
        assert_eq!(ef2.browser.cookies[0].value, "sid=abc");
        assert_eq!(ef2.browser.cookies[0].url, "https://example.org/export.bin");
        assert_eq!(resolved[4].item.filename, "second.bin");
        assert_eq!(resolved[5].item.filename, "third.bin");
        assert_eq!(resolved[6].item.filename, "fourth.bin");
        assert!(decode_wrapped("thun\x64er://a").is_none());
    }

    #[test]
    fn filters_pages_and_images_and_marks_existing_links() {
        let make = |path: &str, kind: &str| SiteGrabItem {
            kind: kind.into(),
            url: format!("https://example.org/{path}"),
            ..Default::default()
        };
        let file = make("download.zip", "file");
        let items = vec![
            make("page.html", "web page"),
            make("picture.png", "image"),
            file.clone(),
            file.clone(),
            make("queued.zip", "Not looked up"),
        ];
        let list = filtered(items, &HashSet::from([file.url]), true, true);
        assert_eq!(
            list.iter()
                .map(|item| item.kind.as_str())
                .collect::<Vec<_>>(),
            ["Already in list", "Not looked up"]
        );
    }

    fn html(body: impl Into<String>) -> (&'static str, String, Vec<u8>) {
        (
            "200 OK",
            "Content-Type: text/html\r\n".into(),
            body.into().into_bytes(),
        )
    }

    fn request(url: String, max_depth: u8) -> SiteGrabRequest {
        SiteGrabRequest {
            url,
            max_depth,
            same_origin_only: true,
            extensions: vec![" .ZIP ".into()],
            include_pattern: "*keep*".into(),
            exclude_pattern: "*skip*".into(),
        }
    }

    #[tokio::test]
    async fn crawls_depth_and_filters_links_and_origins() {
        let (cross, _cross_server) = serve_routes(|_| html("<a href=/keep-cross.zip>")).await;
        let (base, _server) = serve_routes(move |path| match path {
            "/" => html(format!(
                r#"<script>let a = '<a href=/keep-script.zip>';</script>
                <A HREF=level1.html><img src=/keep.png><video src='/keep-0.zip'>
                <source src=/keep-skip.zip><a href={cross}/keep-other.zip><a href=go.html>"#
            )),
            "/level1.html" => html("<audio src=/keep-1.zip><a href=level2.html>"),
            "/level2.html" => html("<a href=/keep-2.zip><a href=level3.html>"),
            "/level3.html" => html("<a href=/keep-3.zip>"),
            "/go.html" => (
                "302 Found",
                format!("Location: {cross}/page.html\r\n"),
                Vec::new(),
            ),
            _ => panic!("crawl exceeded depth"),
        })
        .await;
        let client = rss::feed_http_client(true).unwrap();
        for depth in [0, 1, 2, 100] {
            let result = grab_site(&client, &request(base.clone(), depth), true)
                .await
                .unwrap();
            assert_eq!(result.scanned_pages, usize::from(depth.min(3)) + 1);
            assert_eq!(result.items.len(), result.scanned_pages);
            assert_eq!(result.items[0].filename, "keep-0.zip");
        }
        assert!(grab_site(&client, &request(base.clone(), 2), false)
            .await
            .is_err());
        let mut req = request(base, 1);
        req.same_origin_only = false;
        let result = grab_site(&client, &req, true).await.unwrap();
        assert!(result
            .items
            .iter()
            .any(|item| item.filename == "keep-other.zip"));
        assert!(result
            .items
            .iter()
            .any(|item| item.filename == "keep-cross.zip"));
    }

    #[tokio::test]
    async fn scans_iframes_and_classifies_direct_media() {
        let (base, _server) = serve_routes(|path| match path {
            "/" => html("<iframe src='/player.html'></iframe>"),
            "/player.html" => {
                html("<video src='/clip.mp4'></video><a href='/master.m3u8'>Stream</a>")
            }
            "/clip.mp4" => ("200 OK", "Content-Type: video/mp4\r\n".into(), vec![1; 12]),
            "/stream" => (
                "200 OK",
                "Content-Type: application/mpegurl\r\n".into(),
                b"#EXTM3U".to_vec(),
            ),
            _ => ("404 Not Found", String::new(), Vec::new()),
        })
        .await;
        let client = rss::feed_http_client(true).unwrap();
        let scan = |url| SiteGrabRequest {
            url,
            max_depth: 1,
            same_origin_only: true,
            extensions: Vec::new(),
            include_pattern: String::new(),
            exclude_pattern: String::new(),
        };
        let result = grab_site(&client, &scan(base.clone()), true).await.unwrap();
        assert_eq!(result.scanned_pages, 2);
        assert!(result.items.iter().any(|item| item.filename == "clip.mp4"));
        assert!(result.items.iter().any(|item| item.kind == "stream"));
        let clip = grab_site(&client, &scan(format!("{base}/clip.mp4")), true)
            .await
            .unwrap();
        assert_eq!(clip.items[0].filename, "clip.mp4");
        assert_eq!(clip.items[0].size_bytes, Some(12));
        let manifest = grab_site(&client, &scan(format!("{base}/stream")), true)
            .await
            .unwrap();
        assert_eq!(manifest.items[0].kind, "stream");
    }

    #[tokio::test]
    async fn routes_directory_indexes_to_the_bounded_crawler() {
        let (base, _server) = serve_routes(|path| match path {
            "/" => ("302 Found", "Location: /files/\r\n".into(), Vec::new()),
            "/files/" => html("<title>Index of /files/</title><a href=sub/>Sub</a><a href=../outside.zip>Outside</a>"),
            "/files/sub/" => html("<h1>Index of /files/sub/</h1><a href=keep-item.zip>File</a>"),
            _ => panic!("unexpected directory request: {path}"),
        }).await;
        let client = rss::feed_http_client(true).unwrap();
        let result = grab_site(&client, &request(base, 1), true).await.unwrap();
        assert_eq!(result.scanned_pages, 2);
        assert_eq!(result.items.len(), 1);
        assert_eq!(result.items[0].relative_path, "sub/keep-item.zip");
        assert_eq!(result.items[0].package, "files");
    }

    #[tokio::test]
    async fn caps_pages_and_items() {
        let (base, _server) = serve_routes(|path| {
            if path == "/" {
                return html(
                    (0..40)
                        .map(|i| format!("<a href=/{i}.html>"))
                        .collect::<String>(),
                );
            }
            html(if path == "/0.html" {
                (0..550)
                    .map(|i| format!("<img src=/keep-{i}.zip>"))
                    .collect::<String>()
            } else {
                String::new()
            })
        })
        .await;
        let client = rss::feed_http_client(true).unwrap();
        let mut req = request(base, 2);
        let result = grab_site(&client, &req, true).await.unwrap();
        assert_eq!(result.items.len(), 500);
        req.include_pattern = "nothing-matches".into();
        let result = grab_site(&client, &req, true).await.unwrap();
        assert_eq!(result.scanned_pages, 25);
        assert!(result.items.is_empty());
    }

    #[test]
    fn www_equivalent_origin_checks_hosts_and_schemes() {
        let bare = Url::parse("https://example.com/").unwrap();
        let www = Url::parse("https://www.example.com/").unwrap();
        let http_bare = Url::parse("http://example.com/").unwrap();
        let http_www = Url::parse("http://www.example.com/").unwrap();
        let other = Url::parse("https://other.example.com/").unwrap();
        let ip_a = Url::parse("http://127.0.0.1:8080/").unwrap();
        let ip_b = Url::parse("http://127.0.0.1:8081/").unwrap();

        assert!(rss::is_www_equivalent_origin(&bare, &www));
        assert!(rss::is_www_equivalent_origin(&www, &bare));
        assert!(rss::is_www_equivalent_origin(&http_bare, &www));
        assert!(!rss::is_www_equivalent_origin(&bare, &http_www));
        assert!(!rss::is_www_equivalent_origin(&bare, &other));
        assert!(!rss::is_www_equivalent_origin(&ip_a, &ip_b));
        assert!(rss::is_www_equivalent_origin(&ip_a, &ip_a));
    }

    #[tokio::test]
    async fn extracts_lazy_media_srcset_download_attrs_and_query_filenames() {
        let (base, _server) = serve_routes(|path| match path {
            "/" => html(
                r#"
                <a download href="/get-release">Release</a>
                <a data-href="/files/from-data-href.zip" data-url="/files/from-data-url.zip">Links</a>
                <a href="/download.php?file=archive.zip">PHP DL</a>
                <a href="/get.aspx?filename=dir/setup.exe">ASPX DL</a>
                <a href="/dl?f=manual.pdf">Query DL</a>
                <a href="/manual.bin" download="explicit-manual.pdf">Explicit filename</a>
                <img src="/a.png" data-src="/b.png" data-original="/c.png"
                     srcset="/d-1x.png 1x, /d-2x.png 2x" data-srcset="/e-400.png 400w, /w_800,q_auto/e-800.png 800w">
                <video src="/v1.mp4" data-src="/v2.mp4" poster="/poster.jpg">
                  <source src="/s1.webm" data-src="/s2.webm" srcset="/s3.webp 1x">
                </video>
                <audio src="/a1.mp3" data-src="/a2.flac"></audio>
                <embed src="/doc.pdf">
                <object data="/bundle.tar.gz"></object>
                "#,
            ),
            _ => ("404 Not Found", String::new(), Vec::new()),
        })
        .await;
        let client = rss::feed_http_client(true).unwrap();
        let req = SiteGrabRequest {
            url: base.clone(),
            max_depth: 0,
            same_origin_only: true,
            extensions: Vec::new(),
            include_pattern: String::new(),
            exclude_pattern: String::new(),
        };
        let result = grab_site(&client, &req, true).await.unwrap();
        let names: HashSet<_> = result
            .items
            .iter()
            .map(|item| item.filename.as_str())
            .collect();
        for expected in [
            "get-release",
            "from-data-href.zip",
            "from-data-url.zip",
            "archive.zip",
            "setup.exe",
            "manual.pdf",
            "explicit-manual.pdf",
            "a.png",
            "b.png",
            "c.png",
            "d-1x.png",
            "d-2x.png",
            "e-400.png",
            "e-800.png",
            "v1.mp4",
            "v2.mp4",
            "poster.jpg",
            "s1.webm",
            "s2.webm",
            "s3.webp",
            "a1.mp3",
            "a2.flac",
            "doc.pdf",
            "bundle.tar.gz",
        ] {
            assert!(names.contains(expected), "missing {expected} in {names:?}");
        }

        // Extension filtering works with query-parameter filenames too.
        let filtered = grab_site(
            &client,
            &SiteGrabRequest {
                url: base,
                max_depth: 0,
                same_origin_only: true,
                extensions: vec!["zip".into(), "exe".into()],
                include_pattern: String::new(),
                exclude_pattern: String::new(),
            },
            true,
        )
        .await
        .unwrap();
        let filtered_names: HashSet<_> = filtered
            .items
            .iter()
            .map(|item| item.filename.as_str())
            .collect();
        assert!(filtered_names.contains("archive.zip"));
        assert!(filtered_names.contains("setup.exe"));
        assert!(!filtered_names.contains("manual.pdf"));
    }

    #[test]
    fn srcset_preserves_url_commas_and_skips_invalid_descriptors() {
        assert_eq!(
            parse_srcset_urls(
                " /w_800,q_auto/img.webp 800w, /plain.png, /bad.png unknown(a,b), /two.png 2x "
            ),
            ["/w_800,q_auto/img.webp", "/plain.png", "/two.png"]
        );
    }

    #[tokio::test]
    async fn sends_browser_headers_in_title_case() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0_u8; 512];
            while !buf.ends_with(b"\r\n\r\n") && buf.len() < 8192 {
                let n = conn.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let body = b"<a href=/ok.zip>ok</a>";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            conn.write_all(resp.as_bytes()).await.unwrap();
            conn.write_all(body).await.unwrap();
            String::from_utf8_lossy(&buf).into_owned()
        });
        let client = rss::feed_http_client(true).unwrap();
        let result = grab_site(
            &client,
            &SiteGrabRequest {
                url: base,
                max_depth: 0,
                same_origin_only: true,
                extensions: vec!["zip".into()],
                include_pattern: String::new(),
                exclude_pattern: String::new(),
            },
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.items.len(), 1);
        let raw_req = server.await.unwrap();
        assert!(raw_req.contains("User-Agent: Mozilla/5.0"), "{raw_req}");
        assert!(raw_req.contains("Accept: text/html"), "{raw_req}");
        assert!(
            raw_req.contains("Accept-Language: en-US,en;q=0.9"),
            "{raw_req}"
        );
    }
}
