//! MediaFire JSON API metadata resolver with HTML fallback.
//!
//! Author: Mohamed Sayed
//! Publisher: CipherVaults

use super::form::{link, tags, PageAction};
use super::wetransfer::read_bounded_body;
use super::SiteRefusal;
use crate::http::{validate_download_url, FetchProfile, Http, RequestMethod, Source};
use crate::Result;
use std::time::Duration;
use url::Url;

pub const MAX_API_BYTES: usize = 256 * 1024;
const API_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub fn handles(url: &Url) -> bool {
    is_host(url)
        && (url
            .path()
            .split('/')
            .any(|segment| matches!(segment, "file" | "file_premium"))
            || extract_quick_key(url).is_some())
}

pub fn is_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("mediafire.com" | "www.mediafire.com"))
}

pub(crate) fn is_download_host(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.ends_with(".mediafire.com") && host != "www.mediafire.com" && url.path().len() > 1
    })
}

pub fn extract_quick_key(url: &Url) -> Option<String> {
    let segments: Vec<&str> = url
        .path()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if let Some(key) = match segments.as_slice() {
        ["file" | "file_premium" | "download", key, ..] => Some(*key),
        _ => None,
    } {
        if is_valid_quick_key(key) {
            return Some(key.to_owned());
        }
    }
    if let Some(query) = url.query() {
        for (name, value) in url.query_pairs() {
            if name.eq_ignore_ascii_case("quick_key") && is_valid_quick_key(&value) {
                return Some(value.into_owned());
            }
        }
        let bare = query.trim();
        if !bare.contains('=') && !bare.contains('&') && is_valid_quick_key(bare) {
            return Some(bare.to_owned());
        }
    }
    None
}

pub fn api_links_url(base: &Url, quick_key: &str) -> Option<Url> {
    if !is_valid_quick_key(quick_key) {
        return None;
    }
    let mut url = base.join("/api/1.5/file/get_links.php").ok()?;
    url.query_pairs_mut()
        .append_pair("quick_key", quick_key)
        .append_pair("link_type", "direct_download")
        .append_pair("response_format", "json");
    Some(url)
}

pub fn parse_api_response(
    base: &Url,
    body: &[u8],
    allow_loopback: bool,
) -> std::result::Result<Option<Url>, SiteRefusal> {
    if body.len() > MAX_API_BYTES {
        return Ok(None);
    }
    let Ok(parsed) = serde_json::from_slice::<serde_json::Value>(body) else {
        return Ok(None);
    };
    let Some(response) = parsed.get("response") else {
        return Ok(None);
    };
    if response
        .get("result")
        .and_then(|value| value.as_str())
        .is_some_and(|result| result.eq_ignore_ascii_case("error"))
    {
        let error_code = response.get("error").and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str().and_then(|raw| raw.parse::<u64>().ok()))
        });
        let message = response
            .get("message")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        if matches!(error_code, Some(110..=112))
            || [
                "invalid",
                "removed",
                "deleted",
                "not found",
                "unknown key",
                "no longer available",
            ]
            .iter()
            .any(|phrase| message.contains(phrase))
        {
            return Err(SiteRefusal::MediaFireUnavailable);
        }
        return Ok(None);
    }

    let Some(links) = response.get("links").and_then(|value| value.as_array()) else {
        return Ok(None);
    };
    for entry in links {
        let Some(raw) = entry
            .get("direct_download")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        let Ok(candidate) = validate_download_url(raw, allow_loopback) else {
            continue;
        };
        if candidate != *base && is_allowed_download_host(base, &candidate, allow_loopback) {
            return Ok(Some(candidate));
        }
    }
    Ok(None)
}

pub(crate) async fn resolve_via_api(
    http: &Http,
    source: &Source,
    profile: FetchProfile,
) -> Result<Option<Url>> {
    let Some(quick_key) = extract_quick_key(&source.url) else {
        return Ok(None);
    };
    let Some(api_url) = api_links_url(&source.url, &quick_key) else {
        return Ok(None);
    };
    let api_source = source.for_isolated_mirror(api_url.as_str(), http.allow_loopback)?;
    let mut response = http
        .request(&api_source, profile, RequestMethod::Get, None, None)
        .await?;
    if !response.status().is_success() {
        return Ok(None);
    }
    let body = read_bounded_body(&mut response, MAX_API_BYTES, API_READ_TIMEOUT).await?;
    Ok(parse_api_response(&source.url, &body, http.allow_loopback)?)
}

pub fn download_link(
    base: &Url,
    html: &str,
) -> std::result::Result<Option<PageAction>, SiteRefusal> {
    for tag in tags(html) {
        if tag.name == "a" && tag.get("id").eq_ignore_ascii_case("downloadButton") {
            if let Some(url) = link(base, tag.get("href")).filter(|url| {
                url != base
                    && url.host_str().is_some_and(|host| {
                        host == "mediafire.com" || host.ends_with(".mediafire.com")
                    })
            }) {
                return Ok(Some(PageAction::follow(url)));
            }
        }
    }
    let text = html.to_ascii_lowercase();
    if (base.path() == "/error.php" && base.query_pairs().any(|(name, _)| name == "errno"))
        || [
            "invalid or deleted file",
            "file has been removed",
            "file no longer available",
            "the file you requested has been removed",
            "file not found",
        ]
        .iter()
        .any(|phrase| text.contains(phrase))
    {
        return Err(SiteRefusal::MediaFireUnavailable);
    }
    Ok(None)
}

fn is_valid_quick_key(key: &str) -> bool {
    (6..=32).contains(&key.len()) && key.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn is_allowed_download_host(base: &Url, target: &Url, allow_loopback: bool) -> bool {
    let Some(host) = target.host_str() else {
        return false;
    };
    if host == "mediafire.com" || host.ends_with(".mediafire.com") {
        return true;
    }
    allow_loopback
        && base.host_str() == Some(host)
        && matches!(host, "127.0.0.1" | "::1" | "localhost")
}
