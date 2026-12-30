//! Bounded crawler for server-generated HTTP directory indexes.
use crate::http::{listing_client_with_proxy, validate_download_url};
use crate::proxy::EngineProxyConfig;
use crate::sites::form::tags;
use percent_encoding::percent_decode_str;
use reqwest::{header::CONTENT_TYPE, Response};
use slipstream_protocol::validate_safe_filename_component;
use std::collections::{HashSet, VecDeque};
use url::Url;

pub const MAX_FOLDERS: usize = 500;
pub const MAX_FILES: usize = 10_000;
pub(crate) const MAX_LISTING_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    pub url: String,
    pub relative_path: String,
    pub size_bytes: Option<u64>,
    pub sha256: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FilePackage {
    pub name: String,
    pub files: Vec<ListedFile>,
    pub scanned_pages: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone)]
pub struct CrawlOptions {
    pub max_depth: u8,
    pub max_folders: usize,
    pub max_files: usize,
    pub extensions: Vec<String>,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_folders: MAX_FOLDERS,
            max_files: MAX_FILES,
            extensions: Vec::new(),
        }
    }
}

pub(crate) async fn read_listing(mut response: Response) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| err.without_url().to_string())?
    {
        if bytes.len() + chunk.len() > MAX_LISTING_BYTES {
            return Err("Listing response exceeds the size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

pub(crate) fn decoded_component(raw: &str) -> Option<String> {
    let value = percent_decode_str(raw).decode_utf8().ok()?.into_owned();
    validate_safe_filename_component(&value).ok()?;
    // Avoid ambiguous paths on servers that repeatedly decode percent escapes.
    if value.contains('%') {
        return None;
    }
    Some(value)
}

pub(crate) fn safe_relative_path(path: &str) -> bool {
    path.len() <= 2048
        && path
            .split('/')
            .all(|part| !part.contains('%') && validate_safe_filename_component(part).is_ok())
}

fn index_heading(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("index of /") || lower.starts_with("directory listing for ")
}

fn child_link(root: &Url, folder: &Url, href: &str) -> Option<(Url, String, bool)> {
    if href.is_empty()
        || href.starts_with("//")
        || href.contains(['?', '#', '\\'])
        || href.chars().any(char::is_control)
    {
        return None;
    }
    // Validate raw segments before URL parsing can erase encoded dot segments.
    let path = if let Some((scheme, rest)) = href.split_once("://") {
        if !matches!(scheme, "http" | "https") {
            return None;
        }
        rest.split_once('/')?.1
    } else {
        href.strip_prefix('/').unwrap_or(href)
    };
    if !path
        .trim_end_matches('/')
        .split('/')
        .all(|part| decoded_component(part).is_some())
    {
        return None;
    }
    let target = folder.join(href).ok()?;
    if target.origin() != root.origin()
        || !target.username().is_empty()
        || target.password().is_some()
        || !target.path().starts_with(root.path())
    {
        return None;
    }
    let relative = target.path().strip_prefix(folder.path())?;
    let directory = relative.ends_with('/');
    let name = decoded_component(relative.strip_suffix('/').unwrap_or(relative))?;
    Some((target, name, directory))
}

pub async fn crawl(
    raw: &str,
    options: &CrawlOptions,
    allow_loopback: bool,
) -> Result<Option<FilePackage>, String> {
    crawl_with_proxy(raw, options, allow_loopback, None).await
}

pub async fn crawl_with_proxy(
    raw: &str,
    options: &CrawlOptions,
    allow_loopback: bool,
    proxy: Option<&EngineProxyConfig>,
) -> Result<Option<FilePackage>, String> {
    crawl_inner(raw, None, options, allow_loopback, proxy).await
}

/// Recognize an index using the HTML already fetched by the caller.
pub async fn crawl_from_page(
    root: &Url,
    body: &[u8],
    options: &CrawlOptions,
    allow_loopback: bool,
) -> Result<Option<FilePackage>, String> {
    crawl_from_page_with_proxy(root, body, options, allow_loopback, None).await
}

/// Recognize an index using the HTML already fetched by the caller, routing any
/// follow-up directory fetches through `proxy`.
pub async fn crawl_from_page_with_proxy(
    root: &Url,
    body: &[u8],
    options: &CrawlOptions,
    allow_loopback: bool,
    proxy: Option<&EngineProxyConfig>,
) -> Result<Option<FilePackage>, String> {
    if body.len() > MAX_LISTING_BYTES {
        return Err("Listing response exceeds the size limit".into());
    }
    crawl_inner(root.as_str(), Some(body), options, allow_loopback, proxy).await
}

async fn crawl_inner(
    raw: &str,
    root_body: Option<&[u8]>,
    options: &CrawlOptions,
    allow_loopback: bool,
    proxy: Option<&EngineProxyConfig>,
) -> Result<Option<FilePackage>, String> {
    let root = validate_download_url(raw, allow_loopback).map_err(|err| err.to_string())?;
    if root.query().is_some() || root.fragment().is_some() || !root.path().ends_with('/') {
        return Ok(None);
    }
    if root.path() != "/"
        && !root
            .path()
            .trim_matches('/')
            .split('/')
            .all(|part| decoded_component(part).is_some())
    {
        return Err("Unsafe directory path".into());
    }
    let client = listing_client_with_proxy(proxy, allow_loopback).map_err(|err| err.to_string())?;
    let max_folders = options.max_folders.clamp(1, MAX_FOLDERS);
    let max_files = options.max_files.clamp(1, MAX_FILES);
    let max_depth = options.max_depth.min(10);
    let extensions: HashSet<_> = options
        .extensions
        .iter()
        .map(|ext| ext.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|ext| !ext.is_empty())
        .collect();
    let name = root
        .path()
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .and_then(decoded_component)
        .unwrap_or_else(|| root.host_str().unwrap_or("Directory").to_owned());
    let mut result = FilePackage {
        name,
        ..Default::default()
    };
    let mut seen = HashSet::from([root.clone()]);
    let mut queue = VecDeque::from([(root.clone(), String::new(), 0)]);
    let mut scheduled_folders = 1;
    while let Some((folder, path, depth)) = queue.pop_front() {
        let downloaded;
        let body = if let Some(body) = root_body.filter(|_| depth == 0) {
            body
        } else {
            let page = match client.get(folder.clone()).send().await {
                Ok(response)
                    if response.status().is_success()
                        && response
                            .headers()
                            .get(CONTENT_TYPE)
                            .and_then(|v| v.to_str().ok())
                            .is_none_or(|mime| {
                                mime.split(';').next().is_some_and(|mime| {
                                    mime.trim().eq_ignore_ascii_case("text/html")
                                        || mime.trim().eq_ignore_ascii_case("application/xhtml+xml")
                                })
                            }) =>
                {
                    read_listing(response).await
                }
                Ok(_) if depth == 0 => return Ok(None),
                Ok(_) => continue,
                Err(err) => Err(err.without_url().to_string()),
            };
            downloaded = match page {
                Ok(bytes) => bytes,
                Err(err) if depth == 0 => return Err(err),
                Err(_) => {
                    result.truncated = true;
                    continue;
                }
            };
            &downloaded
        };
        let html = String::from_utf8_lossy(body);
        let elements = tags(&html);
        if !elements.iter().any(|tag| {
            matches!(tag.name.as_str(), "title" | "h1" | "h2") && index_heading(&tag.text)
        }) {
            if depth == 0 {
                return Ok(None);
            }
            continue;
        }
        result.scanned_pages += 1;
        for (index, tag) in elements
            .iter()
            .enumerate()
            .filter(|(_, tag)| tag.name == "a")
        {
            let symlink = tag
                .get("rel")
                .split_ascii_whitespace()
                .any(|rel| rel.eq_ignore_ascii_case("symlink"))
                || tag
                    .get("class")
                    .split_ascii_whitespace()
                    .any(|class| class.eq_ignore_ascii_case("symlink"))
                || tag.text.contains(" -> ")
                || elements
                    .get(index + 1)
                    .is_some_and(|next| next.name == "/a" && next.text.starts_with("->"));
            if symlink {
                continue;
            }
            let Some((url, name, directory)) = child_link(&root, &folder, tag.get("href")) else {
                continue;
            };
            let relative_path = format!("{path}{name}");
            if !safe_relative_path(&relative_path) || seen.contains(&url) {
                continue;
            }
            if directory {
                if depth >= max_depth || scheduled_folders >= max_folders {
                    result.truncated = true;
                } else {
                    seen.insert(url.clone());
                    scheduled_folders += 1;
                    queue.push_back((url, format!("{relative_path}/"), depth + 1));
                }
            } else {
                if !extensions.is_empty()
                    && !name
                        .rsplit_once('.')
                        .is_some_and(|(_, ext)| extensions.contains(&ext.to_ascii_lowercase()))
                {
                    continue;
                }
                if result.files.len() == max_files {
                    result.truncated = true;
                    return Ok(Some(result));
                }
                seen.insert(url.clone());
                result.files.push(ListedFile {
                    url: url.into(),
                    relative_path,
                    size_bytes: None,
                    sha256: None,
                });
            }
        }
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::listing_fixture;

    fn html(body: &str) -> (&'static str, Vec<(&'static str, String)>, String) {
        (
            "200 OK",
            vec![("Content-Type", "text/html".into())],
            body.into(),
        )
    }

    #[tokio::test]
    async fn crawls_breadth_first_with_scope_filters_and_truncation() {
        let (url, requests, _server) = listing_fixture(|path| match path {
            "/root/" => html(
                r#"<title>Index of /root/</title>
                <a href="a/">A</a><a href="b/">B</a><a href="root.zip">Root</a>
                <a href="../outside.zip">Parent</a><a href="/other.zip">Outside</a>
                <a href="%2e%2e/escape.zip">Escape</a><a href="a%2Fb">Not a name</a>
                <a href="https://elsewhere.example/root/evil.zip">Off origin</a>
                <a href="f.zip?fake=1">Query</a><a href="NUL.zip">Reserved</a>
                <a href="alias.zip" rel="symlink">Alias</a><a href="link.zip">Link</a> -&gt; target
                <a href="readme.txt">Readme</a><a href="root.zip">Duplicate</a>"#,
            ),
            "/root/a/" => html(
                r#"<h1>Directory listing for /root/a/</h1>
                <a href="deep/">Deep</a><a href="a.zip">A</a>"#,
            ),
            "/root/b/" => html(r#"<h1>Index of /root/b/</h1><a href="/root/b/b.zip">B</a>"#),
            "/root/a/deep/" => (
                "302 Found",
                vec![("Location", "/outside/".into())],
                String::new(),
            ),
            _ => panic!("unexpected request {path}"),
        })
        .await;
        let options = CrawlOptions {
            max_depth: 1,
            extensions: vec![".ZIP".into()],
            ..Default::default()
        };
        let result = crawl(&format!("{url}/root/"), &options, true)
            .await
            .unwrap()
            .unwrap();
        assert!(result.truncated);
        assert_eq!(result.scanned_pages, 3);
        assert_eq!(
            result
                .files
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            ["root.zip", "a/a.zip", "b/b.zip"]
        );
        assert_eq!(requests(), ["/root/", "/root/a/", "/root/b/"]);

        let capped = CrawlOptions {
            max_folders: 1,
            max_files: 1,
            ..options
        };
        let result = crawl(&format!("{url}/root/"), &capped, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.files.len(), 1);
        assert!(result.truncated);

        let files = CrawlOptions {
            max_files: 1,
            extensions: vec!["zip".into()],
            ..Default::default()
        };
        let result = crawl(&format!("{url}/root/"), &files, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.files.len(), 1);
        assert!(result.truncated);
    }

    #[test]
    fn default_depth_and_windows_path_validation() {
        assert_eq!(CrawlOptions::default().max_depth, 3);
        for bad in [
            "../f",
            "/f",
            "C:/f",
            "nested/COM1.zip",
            "nested/a\\b",
            "nested/%2e%2e",
        ] {
            assert!(!safe_relative_path(bad), "{bad}");
        }
        assert!(safe_relative_path("nested/normal name.zip"));
    }
}
