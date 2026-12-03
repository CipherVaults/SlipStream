use super::form::{link, tags, PageAction};
use super::SiteRefusal;
use url::Url;

pub(crate) fn handles(url: &Url) -> bool {
    is_host(url)
        && url
            .path()
            .split('/')
            .any(|segment| matches!(segment, "file" | "file_premium"))
}

pub(crate) fn is_host(url: &Url) -> bool {
    matches!(url.host_str(), Some("mediafire.com" | "www.mediafire.com"))
}

pub fn download_link(base: &Url, html: &str) -> Result<Option<PageAction>, SiteRefusal> {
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
