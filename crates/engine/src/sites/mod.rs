pub mod form;
pub mod gdrive;
pub mod itchio;
pub mod mediafire;
pub mod wetransfer;

use crate::http::{
    full_metadata, is_html, ranged_metadata_from_ok, request_error, status_error, ContentCoding,
    FetchProfile, Http, Metadata, ProbeMode, RequestMethod, Source,
};
use crate::{EngineError, Result};
use form::{PageAction, MAX_FORM_POSTS};
use reqwest::{Response, StatusCode};
use std::{io::Cursor, time::Duration};
use tokio::io::{AsyncReadExt, BufReader};
use url::Url;

const MAX_PAGE_BYTES: usize = 1024 * 1024;
const MAX_PAGE_ACTIONS: usize = 8;
const PAGE_READ_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SiteRefusal {
    #[error("Google Drive download quota exceeded")]
    DriveQuotaExceeded,
    #[error("Google Drive requires sign-in")]
    DriveSignInRequired,
    #[error("Google Drive denied file access")]
    DriveAccessDenied,
    #[error("MediaFire file is invalid or has been removed")]
    MediaFireUnavailable,
    #[error("WeTransfer link has expired")]
    WeTransferExpired,
    #[error("WeTransfer file is invalid or unavailable")]
    WeTransferUnavailable,
    #[error("WeTransfer transfer requires a password")]
    WeTransferPasswordRequired,
    #[error("itch.io download link has expired")]
    ItchLinkExpired,
    #[error("itch.io file is invalid or unavailable")]
    ItchUnavailable,
    #[error("itch.io download requires sign-in or purchase")]
    ItchAuthRequired,
}

pub(crate) struct ResolvedProbe {
    pub metadata: Metadata,
    pub source: Source,
    pub prefix: Vec<u8>,
    pub resolved: bool,
}

/// Returns `true` when `url` is handled by one of the HTTP engine's built-in
/// file-host resolvers (Google Drive/Docs, MediaFire, WeTransfer, or itch.io).
pub fn is_supported_file_host_url(url: &Url) -> bool {
    if !matches!(url.scheme(), "http" | "https") {
        return false;
    }
    gdrive::handles(url)
        || mediafire::handles(url)
        || mediafire::is_download_host(url)
        || wetransfer::handles(url)
        || itchio::handles(url)
}

pub(crate) fn known_site(source: &Source) -> bool {
    gdrive::handles(&source.url)
        || mediafire::handles(&source.url)
        || wetransfer::handles(&source.url)
        || itchio::is_page_or_api(&source.url)
}

pub(crate) async fn probe(
    http: &Http,
    seed: &Source,
    profile: FetchProfile,
    mode: ProbeMode,
) -> Result<ResolvedProbe> {
    let mut form_posts = 0;
    let result = resolve(http, seed, profile, mode, &mut form_posts).await;
    if form_posts == 0 {
        return result;
    }
    // A response or transport error after submitting a generic HTML form must
    // not restart the whole resolver with a new POST budget.
    result.map_err(|error| match error {
        EngineError::Status { .. } | EngineError::Http(_) => EngineError::Form(Box::new(error)),
        other => other,
    })
}

async fn resolve(
    http: &Http,
    seed: &Source,
    profile: FetchProfile,
    mode: ProbeMode,
    form_posts: &mut usize,
) -> Result<ResolvedProbe> {
    let drive = gdrive::handles(&seed.url);
    let mediafire = mediafire::handles(&seed.url);
    let wetransfer = wetransfer::handles(&seed.url);
    let itchio = itchio::is_page_or_api(&seed.url);
    let mut itch_posts = 0;
    let mapped = gdrive::download_url(&seed.url);
    let suggested_filename = mapped.as_ref().and_then(|mapped| mapped.filename.clone());
    let mut source = match mapped {
        Some(mapped) => seed.for_mirror(mapped.url.as_str(), http.allow_loopback)?,
        None => seed.clone(),
    };
    let mut resolved = source.url != seed.url;
    if mediafire {
        match mediafire::resolve_via_api(http, &source, profile).await {
            Ok(Some(direct)) => {
                source = source.for_isolated_mirror(direct.as_str(), http.allow_loopback)?;
                resolved = true;
            }
            Err(EngineError::Site(refusal)) => return Err(refusal.into()),
            Ok(None) | Err(_) => {}
        }
    }
    let mut metadata = None;
    let mut response = None;
    let mut from_post = false;
    for step in 0..=MAX_PAGE_ACTIONS {
        let mut page = if let Some(response) = response.take() {
            response
        } else if known_site(&source) && !gdrive::is_direct_download(&source.url) {
            from_post = false;
            http.request(&source, profile, RequestMethod::Get, None, None)
                .await?
        } else {
            from_post = false;
            let mut probe = http.probe(&source, profile, mode).await?;
            if let Some(page) = probe.response.take() {
                metadata = Some(probe);
                page
            } else {
                if probe.filename.is_none() {
                    probe.filename = suggested_filename;
                }
                return Ok(ResolvedProbe {
                    metadata: probe,
                    source,
                    prefix: Vec::new(),
                    resolved,
                });
            }
        };
        let provider_page = drive
            && (gdrive::handles(page.url())
                || page.url().host_str() == Some("accounts.google.com"))
            || mediafire && mediafire::is_host(page.url())
            || wetransfer && wetransfer::is_host(page.url())
            || itchio && itchio::is_site_host(page.url());
        let (prefix, html) = if is_html(&page) {
            inspect_page(&mut page).await?
        } else {
            (Vec::new(), None)
        };
        if wetransfer && wetransfer::is_host(page.url()) {
            if step == MAX_PAGE_ACTIONS {
                return Err(EngineError::InvalidResponse("too many download page steps"));
            }
            source = wetransfer::resolve_transfer(http, &source, &page, html.as_deref(), profile)
                .await?;
            drop(page);
            metadata = None;
            from_post = false;
            resolved = true;
            continue;
        }
        if itchio && itchio::is_site_host(page.url()) {
            if let Some(next_source) = itchio::resolve_response(
                http,
                &source,
                &mut page,
                html.as_deref(),
                profile,
                &mut itch_posts,
            )
            .await?
            {
                if step == MAX_PAGE_ACTIONS {
                    return Err(EngineError::InvalidResponse("too many download page steps"));
                }
                source = next_source;
                drop(page);
                metadata = None;
                from_post = false;
                resolved = true;
                continue;
            }
        }
        let mut action = None;
        if let Some(html) = html.as_deref() {
            if drive && provider_page {
                action = gdrive::confirmation(page.url(), html)?;
            } else if mediafire && provider_page {
                action = mediafire::download_link(page.url(), html)?;
            }
            if action.is_none() && page.status().is_success() {
                action = form::waiting_page(page.url(), html);
            }
        }
        let Some(action) = action else {
            if drive && page.url().host_str() == Some("accounts.google.com") {
                return Err(SiteRefusal::DriveSignInRequired.into());
            }
            if !page.status().is_success() {
                return Err(status_error(&page));
            }
            if provider_page && is_html(&page) {
                return Err(EngineError::InvalidResponse(
                    "site did not provide a download link",
                ));
            }
            if resolved && source.url != *page.url() {
                source = source.follow_page(&page, page.url(), http.allow_loopback)?;
            }
            let metadata = if let Some(mut metadata) = metadata.take() {
                metadata.response = Some(page);
                metadata
            } else if !from_post && mode != ProbeMode::Full {
                if let Some(ranged) =
                    ranged_metadata_from_ok(&page, suggested_filename.clone(), None)?
                {
                    drop(page);
                    ranged
                } else {
                    full_metadata(page, suggested_filename, None)?
                }
            } else {
                full_metadata(page, suggested_filename, None)?
            };
            return Ok(ResolvedProbe {
                metadata,
                source,
                prefix,
                resolved,
            });
        };
        metadata = None;
        if step == MAX_PAGE_ACTIONS {
            return Err(EngineError::InvalidResponse("too many download page steps"));
        }
        resolved = true;
        match action {
            PageAction::Follow { url, wait } => {
                source = source.follow_page(&page, &url, http.allow_loopback)?;
                drop(page);
                from_post = false;
                tokio::time::sleep(wait).await;
            }
            PageAction::Post { url, fields } => {
                source = source.follow_page(&page, &url, http.allow_loopback)?;
                drop(page);
                let body = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(fields)
                    .finish();
                response = Some(post(http, &mut source, profile, &body, form_posts).await?);
                from_post = true;
            }
        }
    }
    unreachable!("page loop checks its final step")
}

async fn post(
    http: &Http,
    source: &mut Source,
    profile: FetchProfile,
    body: &str,
    posts: &mut usize,
) -> Result<Response> {
    let exhausted = || EngineError::InvalidResponse("download form exceeded its POST retry limit");
    loop {
        if *posts == MAX_FORM_POSTS {
            return Err(exhausted());
        }
        if *posts > 0 {
            tokio::time::sleep(Duration::from_millis(250 << (*posts - 1))).await;
        }
        *posts += 1;
        let error = match http
            .request(source, profile, RequestMethod::Form(body), None, None)
            .await
        {
            Ok(response)
                if response.status().is_server_error()
                    || matches!(
                        response.status(),
                        StatusCode::TOO_MANY_REQUESTS | StatusCode::REQUEST_TIMEOUT
                    ) =>
            {
                *source = source.follow_page(&response, &source.url, http.allow_loopback)?;
                status_error(&response)
            }
            Ok(response) => return Ok(response),
            Err(error) if error.is_transient() => error,
            Err(error) => return Err(error),
        };
        if *posts == MAX_FORM_POSTS {
            return Err(exhausted());
        }
        tokio::time::sleep(error.retry_after()).await;
    }
}

async fn inspect_page(response: &mut Response) -> Result<(Vec<u8>, Option<String>)> {
    let coding = ContentCoding::from_response(response)?;
    let mut prefix = Vec::new();
    let mut exhausted = false;
    let deadline = tokio::time::Instant::now() + PAGE_READ_TIMEOUT;
    while prefix.len() <= MAX_PAGE_BYTES {
        let Ok(chunk) = tokio::time::timeout_at(deadline, response.chunk()).await else {
            break;
        };
        let Some(chunk) = chunk.map_err(request_error)? else {
            exhausted = true;
            break;
        };
        prefix.extend_from_slice(&chunk);
    }
    let html = if coding == ContentCoding::Identity {
        Some(String::from_utf8_lossy(&prefix[..prefix.len().min(MAX_PAGE_BYTES)]).into_owned())
    } else if exhausted {
        let mut decoded = Vec::new();
        coding
            .decode(BufReader::new(Cursor::new(prefix.clone())))
            .take(MAX_PAGE_BYTES as u64)
            .read_to_end(&mut decoded)
            .await?;
        Some(String::from_utf8_lossy(&decoded).into_owned())
    } else {
        None
    };
    Ok((prefix, html))
}
