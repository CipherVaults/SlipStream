//! SSRF-safe WeTransfer (`wetransfer.com` / `we.tl`) share link resolver.
//!
//! Author: Mohamed Sayed
//! Publisher: CipherVaults

use super::form::tags;
use super::SiteRefusal;
use crate::http::{
    request_error, status_error, validate_download_url, ContentCoding, FetchProfile, Http,
    RequestMethod, Source,
};
use crate::{EngineError, Result};
use reqwest::header::{HeaderName, HeaderValue};
use reqwest::{Response, StatusCode};
use serde_json::json;
use std::io::Cursor;
use std::time::Duration;
use tokio::io::{AsyncReadExt, BufReader};
use url::Url;

pub const MAX_API_BYTES: usize = 256 * 1024;
const API_READ_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WeTransferShare {
    pub transfer_id: String,
    pub recipient_id: Option<String>,
    pub security_hash: String,
}

pub fn is_host(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("wetransfer.com" | "www.wetransfer.com" | "we.tl")
    )
}

pub fn handles(url: &Url) -> bool {
    match url.host_str() {
        Some("we.tl") => url
            .path()
            .split('/')
            .find(|segment| !segment.is_empty())
            .is_some_and(is_safe_token),
        Some("wetransfer.com" | "www.wetransfer.com") => parse_share_url(url).is_some(),
        _ => false,
    }
}

pub fn parse_share_url(url: &Url) -> Option<WeTransferShare> {
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    match segments.as_slice() {
        ["downloads", transfer_id, security_hash]
            if is_safe_token(transfer_id) && is_safe_token(security_hash) =>
        {
            Some(WeTransferShare {
                transfer_id: (*transfer_id).to_owned(),
                recipient_id: None,
                security_hash: (*security_hash).to_owned(),
            })
        }
        ["downloads", transfer_id, recipient_id, security_hash]
            if is_safe_token(transfer_id)
                && is_safe_token(recipient_id)
                && is_safe_token(security_hash) =>
        {
            Some(WeTransferShare {
                transfer_id: (*transfer_id).to_owned(),
                recipient_id: Some((*recipient_id).to_owned()),
                security_hash: (*security_hash).to_owned(),
            })
        }
        _ => None,
    }
}

pub fn extract_csrf_token(html: &str) -> Option<String> {
    for tag in tags(html) {
        if tag.name == "meta" && tag.get("name").eq_ignore_ascii_case("csrf-token") {
            let token = tag.get("content").trim();
            if !token.is_empty() && token.len() <= 512 && !token.chars().any(char::is_control) {
                return Some(token.to_owned());
            }
        }
    }
    None
}

pub fn detect_page_refusal(status: StatusCode, html: &str) -> Option<SiteRefusal> {
    if status == StatusCode::GONE {
        return Some(SiteRefusal::WeTransferExpired);
    }
    if status == StatusCode::NOT_FOUND {
        return Some(SiteRefusal::WeTransferUnavailable);
    }
    let text = html.to_ascii_lowercase();
    if [
        "transfer expired",
        "transfer has expired",
        "download link expired",
        "this transfer has expired",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::WeTransferExpired);
    }
    if [
        "password protected",
        "enter password",
        "requires a password",
        "transfer is protected",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::WeTransferPasswordRequired);
    }
    if [
        "transfer not found",
        "no longer available",
        "has been deleted",
        "invalid transfer",
    ]
    .iter()
    .any(|phrase| text.contains(phrase))
    {
        return Some(SiteRefusal::WeTransferUnavailable);
    }
    None
}

pub fn parse_download_api_response(base: &Url, body: &[u8], allow_loopback: bool) -> Result<Url> {
    if body.len() > MAX_API_BYTES {
        return Err(EngineError::InvalidResponse(
            "WeTransfer API response exceeded size limit",
        ));
    }
    let parsed: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| EngineError::InvalidResponse("invalid WeTransfer API JSON"))?;
    if let Some(direct) = parsed
        .get("direct_link")
        .and_then(|value| value.as_str())
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let resolved = base
            .join(direct)
            .map_err(|_| EngineError::InvalidResponse("invalid WeTransfer direct_link URL"))?;
        return validate_download_url(resolved.as_str(), allow_loopback);
    }

    let message = parsed
        .get("message")
        .or_else(|| parsed.get("error"))
        .or_else(|| parsed.get("state"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if message.contains("expired") {
        return Err(SiteRefusal::WeTransferExpired.into());
    }
    if message.contains("password") {
        return Err(SiteRefusal::WeTransferPasswordRequired.into());
    }
    if message.contains("not found")
        || message.contains("deleted")
        || message.contains("invalid")
        || message.contains("unavailable")
    {
        return Err(SiteRefusal::WeTransferUnavailable.into());
    }
    Err(EngineError::InvalidResponse(
        "WeTransfer API response did not include direct_link",
    ))
}

pub(crate) async fn resolve_transfer(
    http: &Http,
    page_source: &Source,
    page: &Response,
    html: Option<&str>,
    profile: FetchProfile,
) -> Result<Source> {
    if let Some(refusal) = detect_page_refusal(page.status(), html.unwrap_or_default()) {
        return Err(refusal.into());
    }
    if !page.status().is_success() {
        return Err(status_error(page));
    }
    let Some(share) = parse_share_url(page.url()) else {
        return Err(SiteRefusal::WeTransferUnavailable.into());
    };
    let api_path = format!("/api/v4/transfers/{}/download", share.transfer_id);
    let api_url = page
        .url()
        .join(&api_path)
        .map_err(|_| EngineError::InvalidResponse("invalid WeTransfer API endpoint"))?;
    let mut api_source = page_source.follow_page(page, &api_url, http.allow_loopback)?;
    api_source.headers.insert(
        HeaderName::from_static("x-requested-with"),
        HeaderValue::from_static("XMLHttpRequest"),
    );
    if let Some(token) = html.and_then(extract_csrf_token) {
        if let Ok(value) = HeaderValue::from_str(&token) {
            api_source
                .headers
                .insert(HeaderName::from_static("x-csrf-token"), value);
        }
    }
    let payload = match share.recipient_id {
        Some(recipient_id) => json!({
            "security_hash": share.security_hash,
            "recipient_id": recipient_id,
            "intent": "entire_transfer",
        }),
        None => json!({
            "security_hash": share.security_hash,
            "intent": "entire_transfer",
        }),
    };
    let body = payload.to_string();
    let mut response = http
        .request(&api_source, profile, RequestMethod::Json(&body), None, None)
        .await?;
    let bytes = read_bounded_body(&mut response, MAX_API_BYTES, API_READ_TIMEOUT).await?;
    match response.status() {
        StatusCode::GONE => return Err(SiteRefusal::WeTransferExpired.into()),
        StatusCode::NOT_FOUND => return Err(SiteRefusal::WeTransferUnavailable.into()),
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            if let Err(EngineError::Site(refusal)) =
                parse_download_api_response(page.url(), &bytes, http.allow_loopback)
            {
                return Err(refusal.into());
            }
            return Err(status_error(&response));
        }
        status if !status.is_success() => {
            if let Err(EngineError::Site(refusal)) =
                parse_download_api_response(page.url(), &bytes, http.allow_loopback)
            {
                return Err(refusal.into());
            }
            return Err(status_error(&response));
        }
        _ => {}
    }
    let direct_link = parse_download_api_response(page.url(), &bytes, http.allow_loopback)?;
    page_source.for_isolated_mirror(direct_link.as_str(), http.allow_loopback)
}

pub(crate) async fn read_bounded_body(
    response: &mut Response,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let coding = ContentCoding::from_response(response)?;
    let mut raw = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    while raw.len() <= limit {
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| EngineError::InvalidResponse("site API response timed out"))?
            .map_err(request_error)?;
        let Some(chunk) = chunk else {
            break;
        };
        if raw.len() + chunk.len() > limit {
            return Err(EngineError::InvalidResponse(
                "site API response exceeded size limit",
            ));
        }
        raw.extend_from_slice(&chunk);
    }
    if coding == ContentCoding::Identity {
        return Ok(raw);
    }
    let mut decoded = Vec::new();
    coding
        .decode(BufReader::new(Cursor::new(raw)))
        .take((limit + 1) as u64)
        .read_to_end(&mut decoded)
        .await?;
    if decoded.len() > limit {
        return Err(EngineError::InvalidResponse(
            "site API response exceeded size limit",
        ));
    }
    Ok(decoded)
}

fn is_safe_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}
