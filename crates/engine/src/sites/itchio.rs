//! SSRF-safe itch.io download & expired-link auto-refresh resolver.
//!
//! Recognizes `itch.io/game/download/<token>`, `<creator>.itch.io/<game>/download/<token>`,
//! `<creator>.itch.io/<game>/file/<upload_id>`, API upload download endpoints, and
//! `*.itch.zone` CDN URLs with strict public-IP SSRF checks on every resolved target.

use super::form::{hidden_fields, link, tags, MAX_FORM_POSTS};
use super::wetransfer::read_bounded_body;
use super::SiteRefusal;
use crate::hosts::host_key;
use crate::http::{status_error, validate_download_url, FetchProfile, Http, RequestMethod, Source};
use crate::{EngineError, Result};
use reqwest::header::{HeaderName, HeaderValue, CONTENT_TYPE};
use reqwest::{Response, StatusCode};
use std::time::Duration;
use url::Url;

pub const MAX_API_BYTES: usize = 256 * 1024;
const API_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItchUrlKind {
    /// `https://itch.io/game/download/<token>` or `https://<creator>.itch.io/<game>/download/<token>`
    GameDownloadPage { download_token: String },
    /// `https://<creator>.itch.io/<game>/file/<upload_id>` or `/api/1/.../upload/<upload_id>/download`
    UploadEndpoint { upload_id: String },
    /// `https://<sub.>.itch.zone/...` signed CDN URL that may expire with HTTP 403/410
    CdnDownload { upload_id: Option<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ItchAction {
    DirectUrl(Url),
    PostUpload {
        url: Url,
        csrf_token: Option<String>,
    },
    PostForm {
        url: Url,
        fields: Vec<(String, String)>,
    },
}

pub fn is_site_host(url: &Url) -> bool {
    let Some(raw) = url.host_str() else {
        return false;
    };
    let host = host_key(raw);
    host == "itch.io"
        || host == "www.itch.io"
        || (host.ends_with(".itch.io") && host.len() > ".itch.io".len())
}

pub fn is_cdn_host(url: &Url) -> bool {
    let Some(raw) = url.host_str() else {
        return false;
    };
    let host = host_key(raw);
    host == "itch.zone" || (host.ends_with(".itch.zone") && host.len() > ".itch.zone".len())
}

pub fn is_host(url: &Url) -> bool {
    is_site_host(url) || is_cdn_host(url)
}

pub fn classify_url(url: &Url) -> Option<ItchUrlKind> {
    let raw_host = url.host_str()?;
    let host = host_key(raw_host);
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    if is_cdn_host(url) {
        if segments.is_empty() {
            return None;
        }
        let upload_id = match segments.as_slice() {
            ["upload2", "game", _, upload_id, ..] | ["upload", _, upload_id, ..]
                if is_numeric_id(upload_id) =>
            {
                Some((*upload_id).to_owned())
            }
            _ => None,
        };
        return Some(ItchUrlKind::CdnDownload { upload_id });
    }

    if !is_site_host(url) {
        return None;
    }

    if matches!(host.as_str(), "itch.io" | "www.itch.io") {
        match segments.as_slice() {
            ["game", "download", token] if is_safe_token(token) => {
                return Some(ItchUrlKind::GameDownloadPage {
                    download_token: (*token).to_owned(),
                });
            }
            ["api", "1", key, "upload", upload_id, "download"]
                if is_safe_token(key) && is_numeric_id(upload_id) =>
            {
                return Some(ItchUrlKind::UploadEndpoint {
                    upload_id: (*upload_id).to_owned(),
                });
            }
            _ => return None,
        }
    }

    // Creator subdomain: `<creator>.itch.io/<game>/download/<token>` or `/<game>/file/<upload_id>`
    match segments.as_slice() {
        [game, "download", token] if is_safe_slug(game) && is_safe_token(token) => {
            Some(ItchUrlKind::GameDownloadPage {
                download_token: (*token).to_owned(),
            })
        }
        [game, "file", upload_id] if is_safe_slug(game) && is_numeric_id(upload_id) => {
            Some(ItchUrlKind::UploadEndpoint {
                upload_id: (*upload_id).to_owned(),
            })
        }
        _ => None,
    }
}

pub fn handles(url: &Url) -> bool {
    classify_url(url).is_some()
}

pub fn is_page_or_api(url: &Url) -> bool {
    matches!(
        classify_url(url),
        Some(ItchUrlKind::GameDownloadPage { .. } | ItchUrlKind::UploadEndpoint { .. })
    )
}

pub fn is_expired_cdn_url(url: &Url) -> bool {
    matches!(classify_url(url), Some(ItchUrlKind::CdnDownload { .. }))
}

/// If a download starts from a `*.itch.zone` CDN URL and has an itch.io referrer
/// page, validate the referrer SSRF-safely and return it as a refresh seed.
pub fn derive_refresh_seed_url(
    cdn_url: &Url,
    referrer: Option<&str>,
    allow_loopback: bool,
) -> Option<Url> {
    if !is_expired_cdn_url(cdn_url) {
        return None;
    }
    let raw = referrer?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = validate_download_url(raw, allow_loopback).ok()?;
    is_page_or_api(&parsed).then_some(parsed)
}

pub fn extract_csrf_token(html: &str) -> Option<String> {
    for tag in tags(html) {
        if tag.name == "meta" {
            let name = tag.get("name");
            if name.eq_ignore_ascii_case("csrf_token") || name.eq_ignore_ascii_case("csrf-token") {
                let token = tag.get("value").trim();
                let token = if token.is_empty() {
                    tag.get("content").trim()
                } else {
                    token
                };
                if is_valid_csrf(token) {
                    return Some(token.to_owned());
                }
            }
        } else if tag.name == "input"
            && tag.get("name").eq_ignore_ascii_case("csrf_token")
            && is_valid_csrf(tag.get("value").trim())
        {
            return Some(tag.get("value").trim().to_owned());
        }
    }
    None
}

pub fn detect_refusal(status: StatusCode, html: &str) -> Option<SiteRefusal> {
    if status == StatusCode::GONE {
        return Some(SiteRefusal::ItchLinkExpired);
    }
    if status == StatusCode::NOT_FOUND {
        return Some(SiteRefusal::ItchUnavailable);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Some(SiteRefusal::ItchAuthRequired);
    }
    let text = html.to_ascii_lowercase();
    if [
        "download key has expired",
        "download link has expired",
        "link has expired",
        "expired download",
        "invalid download key",
        "token expired",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::ItchLinkExpired);
    }
    if [
        "log in to download",
        "sign in to download",
        "must purchase",
        "requires a download key",
        "access denied",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::ItchAuthRequired);
    }
    if [
        "page not found",
        "game has been removed",
        "upload not found",
        "invalid upload",
        "no longer available",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::ItchUnavailable);
    }
    None
}

/// Parse an itch.io JSON download endpoint response (`{"url": "https://..."}`) and
/// validate the returned target URL with strict SSRF checks.
pub fn parse_download_json(base: &Url, body: &[u8], allow_loopback: bool) -> Result<Url> {
    if body.len() > MAX_API_BYTES {
        return Err(EngineError::InvalidResponse(
            "itch.io API response exceeded size limit",
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| EngineError::InvalidResponse("invalid itch.io API JSON"))?;

    if let Some(raw_url) = parsed
        .get("url")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let resolved = base
            .join(raw_url)
            .map_err(|_| EngineError::InvalidResponse("invalid itch.io download URL"))?;
        return validate_download_url(resolved.as_str(), allow_loopback);
    }

    let mut combined = String::new();
    if let Some(errors) = parsed.get("errors").and_then(|value| value.as_array()) {
        for err in errors {
            if let Some(text) = err.as_str() {
                combined.push_str(&text.to_ascii_lowercase());
                combined.push(' ');
            }
        }
    }
    for key in ["error", "message"] {
        if let Some(text) = parsed.get(key).and_then(|value| value.as_str()) {
            combined.push_str(&text.to_ascii_lowercase());
            combined.push(' ');
        }
    }
    if combined.contains("expired") || combined.contains("invalid key") {
        return Err(SiteRefusal::ItchLinkExpired.into());
    }
    if combined.contains("login")
        || combined.contains("sign in")
        || combined.contains("unauthorized")
        || combined.contains("purchase")
        || combined.contains("forbidden")
    {
        return Err(SiteRefusal::ItchAuthRequired.into());
    }
    if combined.contains("not found")
        || combined.contains("invalid upload")
        || combined.contains("removed")
        || combined.contains("unavailable")
    {
        return Err(SiteRefusal::ItchUnavailable.into());
    }

    Err(EngineError::InvalidResponse(
        "itch.io API response did not include a download url",
    ))
}

/// Extract a direct CDN URL or upload POST action from an itch.io HTML download page.
pub fn extract_download_action(
    base: &Url,
    html: &str,
    allow_loopback: bool,
) -> Result<Option<ItchAction>> {
    if let Some(refusal) = detect_refusal(StatusCode::OK, html) {
        return Err(refusal.into());
    }
    let csrf = extract_csrf_token(html);
    let parsed_tags = tags(html);

    // 1. Direct CDN link in an anchor tag (`*.itch.zone`).
    for tag in &parsed_tags {
        if tag.name == "a" {
            if let Some(url) = link(base, tag.get("href")) {
                if is_cdn_host(&url) {
                    let safe = validate_download_url(url.as_str(), allow_loopback)?;
                    return Ok(Some(ItchAction::DirectUrl(safe)));
                }
            }
        }
    }

    // 2. Upload button with `data-upload_id="<digits>"`.
    for tag in &parsed_tags {
        if matches!(tag.name.as_str(), "a" | "button") {
            let upload_id = tag.get("data-upload_id").trim();
            if is_numeric_id(upload_id) {
                if let Some(upload_url) = build_upload_post_url(base, upload_id, allow_loopback)? {
                    return Ok(Some(ItchAction::PostUpload {
                        url: upload_url,
                        csrf_token: csrf,
                    }));
                }
            }
        }
    }

    // 3. Explicit upload form posting to a same-origin `/file/<upload_id>` endpoint.
    for (index, tag) in parsed_tags.iter().enumerate() {
        if tag.name == "form" && tag.get("method").eq_ignore_ascii_case("post") {
            if let Some(action_url) = link(base, tag.get("action")) {
                if action_url.origin() == base.origin()
                    && action_url.path().contains("/file/")
                    && validate_download_url(action_url.as_str(), allow_loopback).is_ok()
                {
                    let controls = &parsed_tags[index + 1..];
                    if let Some(end) = controls.iter().position(|t| t.name == "/form") {
                        let mut fields = hidden_fields(&controls[..end]);
                        if let Some(token) = csrf.as_ref() {
                            if !fields
                                .iter()
                                .any(|(k, _)| k.eq_ignore_ascii_case("csrf_token"))
                            {
                                fields.push(("csrf_token".into(), token.clone()));
                            }
                        }
                        return Ok(Some(ItchAction::PostForm {
                            url: action_url,
                            fields,
                        }));
                    }
                }
            }
        }
    }

    Ok(None)
}

fn build_upload_post_url(base: &Url, upload_id: &str, allow_loopback: bool) -> Result<Option<Url>> {
    let Some(raw_host) = base.host_str() else {
        return Ok(None);
    };
    let host = host_key(raw_host);
    let segments: Vec<&str> = base
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let (path, key) = if matches!(host.as_str(), "itch.io" | "www.itch.io") {
        match segments.as_slice() {
            ["game", "download", token] if is_safe_token(token) => {
                (format!("/file/{upload_id}"), Some(*token))
            }
            _ => return Ok(None),
        }
    } else if host.ends_with(".itch.io") && host.len() > ".itch.io".len() {
        match segments.as_slice() {
            [game, "download", token] if is_safe_slug(game) && is_safe_token(token) => {
                (format!("/{game}/file/{upload_id}"), Some(*token))
            }
            _ => return Ok(None),
        }
    } else {
        return Ok(None);
    };
    let mut url = base
        .join(&path)
        .map_err(|_| EngineError::InvalidResponse("invalid itch.io upload endpoint"))?;
    url.set_query(None);
    url.set_fragment(None);
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("source", "game_download");
        if let Some(key) = key {
            query.append_pair("key", key);
        }
    }
    let validated = validate_download_url(url.as_str(), allow_loopback)?;
    if validated.origin() != base.origin() {
        return Ok(None);
    }
    Ok(Some(validated))
}

pub(crate) fn is_json_response(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            let mime = value.split(';').next().unwrap_or_default().trim();
            mime.eq_ignore_ascii_case("application/json") || mime.eq_ignore_ascii_case("text/json")
        })
}

pub(crate) async fn resolve_response(
    http: &Http,
    page_source: &Source,
    page: &mut Response,
    html: Option<&str>,
    profile: FetchProfile,
    posts: &mut usize,
) -> Result<Option<Source>> {
    if is_json_response(page) {
        let bytes = read_bounded_body(page, MAX_API_BYTES, API_READ_TIMEOUT).await?;
        let status = page.status();
        if status == StatusCode::GONE {
            return Err(SiteRefusal::ItchLinkExpired.into());
        }
        if status == StatusCode::NOT_FOUND {
            return Err(SiteRefusal::ItchUnavailable.into());
        }
        if !status.is_success() {
            if let Err(EngineError::Site(refusal)) =
                parse_download_json(page.url(), &bytes, http.allow_loopback)
            {
                return Err(refusal.into());
            }
            return Err(status_error(page));
        }
        let direct = parse_download_json(page.url(), &bytes, http.allow_loopback)?;
        return Ok(Some(
            page_source.for_isolated_mirror(direct.as_str(), http.allow_loopback)?,
        ));
    }

    let Some(html) = html else {
        return Ok(None);
    };

    if let Some(refusal) = detect_refusal(page.status(), html) {
        return Err(refusal.into());
    }
    if !page.status().is_success() {
        return Err(status_error(page));
    }

    let Some(action) = extract_download_action(page.url(), html, http.allow_loopback)? else {
        return Ok(None);
    };

    match action {
        ItchAction::DirectUrl(direct) => Ok(Some(
            page_source.for_isolated_mirror(direct.as_str(), http.allow_loopback)?,
        )),
        ItchAction::PostUpload { url, csrf_token } => {
            let mut fields = Vec::new();
            if let Some(token) = csrf_token {
                fields.push(("csrf_token".to_owned(), token));
            }
            post_upload_for_direct_url(http, page_source, page, &url, &fields, profile, posts)
                .await
                .map(Some)
        }
        ItchAction::PostForm { url, fields } => {
            post_upload_for_direct_url(http, page_source, page, &url, &fields, profile, posts)
                .await
                .map(Some)
        }
    }
}

async fn post_upload_for_direct_url(
    http: &Http,
    page_source: &Source,
    page: &Response,
    upload_url: &Url,
    fields: &[(String, String)],
    profile: FetchProfile,
    posts: &mut usize,
) -> Result<Source> {
    let exhausted = || EngineError::InvalidResponse("download form exceeded its POST retry limit");
    let wrap_post_error = |error: EngineError| match error {
        EngineError::Status { .. } | EngineError::Http(_) => EngineError::Form(Box::new(error)),
        other => other,
    };

    let mut post_source = page_source.follow_page(page, upload_url, http.allow_loopback)?;
    post_source.headers.insert(
        HeaderName::from_static("x-requested-with"),
        HeaderValue::from_static("XMLHttpRequest"),
    );
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .finish();

    loop {
        if *posts >= MAX_FORM_POSTS {
            return Err(exhausted());
        }
        if *posts > 0 {
            tokio::time::sleep(Duration::from_millis(250 << (*posts - 1))).await;
        }
        *posts += 1;

        let mut response = match http
            .request(
                &post_source,
                profile,
                RequestMethod::Form(&body),
                None,
                None,
            )
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_transient() => {
                if *posts >= MAX_FORM_POSTS {
                    return Err(exhausted());
                }
                tokio::time::sleep(error.retry_after()).await;
                continue;
            }
            Err(error) => return Err(wrap_post_error(error)),
        };

        let status = response.status();
        if status.is_server_error()
            || matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
            )
        {
            let retry_after = status_error(&response).retry_after();
            post_source =
                post_source.follow_page(&response, &post_source.url, http.allow_loopback)?;
            if *posts >= MAX_FORM_POSTS {
                return Err(exhausted());
            }
            tokio::time::sleep(retry_after).await;
            continue;
        }

        let bytes = match read_bounded_body(&mut response, MAX_API_BYTES, API_READ_TIMEOUT).await {
            Ok(bytes) => bytes,
            Err(error) if error.is_transient() => {
                if *posts >= MAX_FORM_POSTS {
                    return Err(exhausted());
                }
                tokio::time::sleep(error.retry_after()).await;
                continue;
            }
            Err(error) => return Err(wrap_post_error(error)),
        };

        if status == StatusCode::GONE {
            return Err(SiteRefusal::ItchLinkExpired.into());
        }
        if status == StatusCode::NOT_FOUND {
            return Err(SiteRefusal::ItchUnavailable.into());
        }
        if !status.is_success() {
            if let Err(EngineError::Site(refusal)) =
                parse_download_json(page.url(), &bytes, http.allow_loopback)
            {
                return Err(refusal.into());
            }
            return Err(wrap_post_error(status_error(&response)));
        }
        let direct = parse_download_json(page.url(), &bytes, http.allow_loopback)?;
        return page_source.for_isolated_mirror(direct.as_str(), http.allow_loopback);
    }
}

fn is_numeric_id(value: &str) -> bool {
    (1..=20).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn is_safe_token(value: &str) -> bool {
    (4..=256).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn is_safe_slug(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn is_valid_csrf(token: &str) -> bool {
    !token.is_empty() && token.len() <= 512 && !token.chars().any(char::is_control)
}
