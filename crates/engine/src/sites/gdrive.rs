use super::form::{hidden_fields, link, tags, PageAction};
use super::SiteRefusal;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveDownload {
    pub url: Url,
    pub filename: Option<String>,
}

pub fn download_url(source: &Url) -> Option<DriveDownload> {
    let parts: Vec<_> = source.path_segments()?.collect();
    let (url, filename) = match (source.host_str()?, parts.as_slice()) {
        ("drive.google.com", ["file", "d", id, ..]) if valid_id(id) => (file_url(source, id), None),
        ("drive.google.com", ["open"] | ["open", ""]) => {
            let id = source.query_pairs().find(|(name, _)| name == "id")?.1;
            if !valid_id(&id) {
                return None;
            }
            (file_url(source, &id), None)
        }
        ("docs.google.com", [kind, "d", id, rest @ ..]) if valid_id(id) => {
            if matches!(rest.first(), Some(&"export")) {
                return None;
            }
            let extension = match *kind {
                "document" => "docx",
                "spreadsheets" => "xlsx",
                "presentation" => "pptx",
                "drawings" => "png",
                _ => return None,
            };
            let mut url = source.clone();
            url.set_query(None);
            url.set_fragment(None);
            if matches!(*kind, "presentation" | "drawings") {
                url.set_path(&format!("/{kind}/d/{id}/export/{extension}"));
            } else {
                url.set_path(&format!("/{kind}/d/{id}/export"));
                url.query_pairs_mut().append_pair("format", extension);
            }
            (url, Some(format!("{id}.{extension}")))
        }
        _ => return None,
    };
    Some(DriveDownload { url, filename })
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn file_url(source: &Url, id: &str) -> Url {
    let mut url = source.clone();
    url.set_path("/uc");
    url.set_query(None);
    url.set_fragment(None);
    let mut query = url.query_pairs_mut();
    query
        .append_pair("export", "download")
        .append_pair("id", id);
    for (key, value) in source.query_pairs().filter(|(key, _)| key == "resourcekey") {
        query.append_pair(&key, &value);
    }
    drop(query);
    url
}

pub(crate) fn handles(url: &Url) -> bool {
    matches!(
        url.host_str(),
        Some("drive.google.com" | "drive.usercontent.google.com" | "docs.google.com")
    )
}

pub(crate) fn is_direct_download(url: &Url) -> bool {
    url.host_str() == Some("drive.usercontent.google.com")
        && url.path().split('/').any(|part| part == "download")
}

pub fn confirmation(base: &Url, html: &str) -> Result<Option<PageAction>, SiteRefusal> {
    explicit_refusal(base, html)?;
    let tags = tags(html);
    for (index, tag) in tags.iter().enumerate() {
        if tag.name == "form" && tag.get("id").eq_ignore_ascii_case("download-form") {
            let Some(mut url) = link(base, tag.get("action")).filter(handles) else {
                continue;
            };
            let controls = &tags[index + 1..];
            let Some(end) = controls.iter().position(|tag| tag.name == "/form") else {
                continue;
            };
            let fields = hidden_fields(&controls[..end]);
            if tag.get("method").eq_ignore_ascii_case("post") {
                if base.origin() == url.origin() {
                    return Ok(Some(PageAction::Post { url, fields }));
                }
                continue;
            }
            url.query_pairs_mut().extend_pairs(fields);
            if is_confirmation(&url) {
                return Ok(Some(PageAction::follow(url)));
            }
        }
        if tag.name == "a" {
            if let Some(url) = link(base, tag.get("href")).filter(is_confirmation) {
                return Ok(Some(PageAction::follow(url)));
            }
        }
    }
    Ok(None)
}

fn is_confirmation(url: &Url) -> bool {
    handles(url)
        && url
            .path()
            .split('/')
            .any(|part| matches!(part, "uc" | "download"))
        && url
            .query_pairs()
            .any(|(key, value)| matches!(key.as_ref(), "confirm" | "uuid") && !value.is_empty())
}

fn explicit_refusal(base: &Url, html: &str) -> Result<(), SiteRefusal> {
    let text = html.to_ascii_lowercase();
    let has = |phrases: &[&str]| phrases.iter().any(|phrase| text.contains(phrase));
    if has(&[
        "download quota",
        "quota exceeded",
        "too many users have viewed or downloaded",
    ]) {
        Err(SiteRefusal::DriveQuotaExceeded)
    } else if has(&[
        "you need access",
        "you don't have access",
        "you do not have access",
        "access denied",
        "request access",
    ]) {
        Err(SiteRefusal::DriveAccessDenied)
    } else if base.host_str() == Some("accounts.google.com")
        || has(&[
            "sign in to continue",
            "sign-in required",
            "login required",
            "you must sign in",
        ])
    {
        Err(SiteRefusal::DriveSignInRequired)
    } else {
        Ok(())
    }
}
