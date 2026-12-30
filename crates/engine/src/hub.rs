//! Resolve provider pages into downloadable files without trusting asset paths from HTML.
use crate::folder::{
    decoded_component, read_listing, safe_relative_path, FilePackage, ListedFile, MAX_FILES,
    MAX_FOLDERS,
};
use crate::http::listing_client_with_proxy;
use crate::proxy::EngineProxyConfig;
use crate::sites::form::tags;
use futures_util::{stream, StreamExt};
use reqwest::{
    header::{LINK, RETRY_AFTER},
    Client, RequestBuilder, Response, StatusCode,
};
use serde::{de::DeserializeOwned, Deserialize};
use slipstream_protocol::{sanitize_filename, validate_http_url, validate_safe_filename_component};
use std::collections::{HashSet, VecDeque};
use std::time::Duration;
use url::Url;

const HF: &str = "https://huggingface.co";
const GITHUB: &str = "https://github.com";
const GITHUB_API: &str = "https://api.github.com";
const DRIVE: &str = "https://drive.google.com";
const DRIVE_API: &str = "https://www.googleapis.com";
const MAX_PAGES: usize = 500;

fn endpoint(base: &str, parts: &[&str]) -> Url {
    let mut url = Url::parse(base).expect("valid provider origin");
    url.path_segments_mut()
        .expect("provider URL has path segments")
        .pop_if_empty()
        .extend(parts);
    url
}

fn provider_url(url: &Url, base: &str) -> bool {
    url.origin() == endpoint(base, &[]).origin()
        && url.username().is_empty()
        && url.password().is_none()
}

fn sha256(raw: &str) -> Option<String> {
    let hex = raw.strip_prefix("sha256:").unwrap_or(raw);
    (hex.len() == 64 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| hex.to_ascii_lowercase())
}

fn id(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 128
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn repo_name(raw: &str) -> bool {
    validate_safe_filename_component(raw).is_ok()
        && raw.len() <= 100
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn path(url: &Url) -> Vec<&str> {
    url.path().trim_matches('/').split('/').collect()
}

async fn send(request: RequestBuilder) -> Result<Response, String> {
    let response = request
        .send()
        .await
        .map_err(|err| err.without_url().to_string())?;
    if response.status().is_success() {
        return Ok(response);
    }
    if matches!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::FORBIDDEN
    ) {
        if let Some(value) = response
            .headers()
            .get(RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
        {
            let when = value
                .parse::<u64>()
                .map(|seconds| format!("in {seconds} seconds"))
                .ok()
                .or_else(|| {
                    chrono::DateTime::parse_from_rfc2822(value)
                        .ok()
                        .map(|date| format!("after {date}"))
                });
            if let Some(when) = when {
                return Err(format!("Provider rate limit reached. Retry {when}."));
            }
        }
        if response.status() == StatusCode::TOO_MANY_REQUESTS
            || response
                .headers()
                .get("x-ratelimit-remaining")
                .is_some_and(|v| v == "0")
        {
            return Err("Provider rate limit reached. Retry after the limit resets.".into());
        }
    }
    Err(format!(
        "Provider returned HTTP {}",
        response.status().as_u16()
    ))
}

async fn json<T: DeserializeOwned>(response: Response) -> Result<T, String> {
    let bytes = read_listing(response).await?;
    serde_json::from_slice(&bytes).map_err(|_| "Invalid provider listing response".into())
}

fn next_link(response: &Response, scope: &Url) -> Result<Option<Url>, String> {
    for header in response.headers().get_all(LINK) {
        let Ok(header) = header.to_str() else {
            continue;
        };
        for link in header.split(',') {
            let Some((target, params)) = link.trim().split_once('>') else {
                continue;
            };
            if !params
                .split(';')
                .any(|param| matches!(param.trim(), "rel=\"next\"" | "rel=next"))
            {
                continue;
            }
            let target = target
                .strip_prefix('<')
                .ok_or("Invalid provider pagination link")?;
            let next = response
                .url()
                .join(target)
                .map_err(|_| "Invalid provider pagination link")?;
            if next.origin() != scope.origin()
                || next.path() != scope.path()
                || next.fragment().is_some()
                || !next.username().is_empty()
                || next.password().is_some()
                || (scope
                    .query_pairs()
                    .any(|(key, value)| key == "recursive" && value == "true")
                    && !next
                        .query_pairs()
                        .any(|(key, value)| key == "recursive" && value == "true"))
            {
                return Err("Provider pagination left the requested API endpoint".into());
            }
            return Ok(Some(next));
        }
    }
    Ok(None)
}

pub async fn resolve(raw: &str, hf_token: Option<&str>) -> Result<Option<FilePackage>, String> {
    resolve_with_proxy(raw, hf_token, None).await
}

pub async fn resolve_with_proxy(
    raw: &str,
    hf_token: Option<&str>,
    proxy: Option<&EngineProxyConfig>,
) -> Result<Option<FilePackage>, String> {
    let url = validate_http_url(raw).map_err(|err| err.to_string())?;
    let parts = path(&url);
    let client = || listing_client_with_proxy(proxy, false).map_err(|err| err.to_string());
    if provider_url(&url, HF) {
        if let Some(repo) = HfRepo::parse(&parts) {
            return hugging_face(&client()?, HF, repo, hf_token).await.map(Some);
        }
    } else if provider_url(&url, GITHUB) {
        if let Some(release) = GitHubRelease::parse(&parts) {
            return github_release(&client()?, GITHUB_API, release)
                .await
                .map(Some);
        }
    } else if provider_url(&url, DRIVE) {
        if let Some(folder) = drive_folder_id(&parts) {
            let key = url
                .query_pairs()
                .find(|(name, value)| name == "resourcekey" && id(value))
                .map(|(_, value)| value.into_owned());
            let client = client()?;
            let mut package = drive_folder(&client, DRIVE, folder, key.as_deref()).await?;
            if let Ok(token) = std::env::var("SLIPSTREAM_GOOGLE_DRIVE_TOKEN") {
                if !token.trim().is_empty() {
                    drive_digests(&client, DRIVE_API, token.trim(), &mut package.files).await;
                }
            }
            return Ok(Some(package));
        }
    }
    Ok(None)
}

struct HfRepo<'a> {
    owner: &'a str,
    name: &'a str,
    dataset: bool,
    revision: String,
    folder: Vec<String>,
}

impl<'a> HfRepo<'a> {
    fn parse(parts: &[&'a str]) -> Option<Self> {
        let (dataset, parts) = match parts {
            ["datasets", rest @ ..] => (true, rest),
            other => (false, other),
        };
        let [owner, name, rest @ ..] = parts else {
            return None;
        };
        if !repo_name(owner) || !repo_name(name) {
            return None;
        }
        let (revision, folder) = match rest {
            [] => ("main".into(), Vec::new()),
            ["tree", revision, folder @ ..] => {
                let revision = percent_encoding::percent_decode_str(revision)
                    .decode_utf8()
                    .ok()?;
                if !revision.split('/').all(repo_name) {
                    return None;
                }
                let folder = folder
                    .iter()
                    .map(|part| decoded_component(part))
                    .collect::<Option<_>>()?;
                (revision.into_owned(), folder)
            }
            _ => return None,
        };
        Some(Self {
            owner,
            name,
            dataset,
            revision,
            folder,
        })
    }
}

#[derive(Deserialize)]
struct HfRevision {
    sha: String,
}

#[derive(Deserialize)]
struct HfEntry {
    #[serde(rename = "type")]
    kind: String,
    path: String,
    size: Option<u64>,
    lfs: Option<HfLfs>,
}

#[derive(Deserialize)]
struct HfLfs {
    oid: String,
    size: Option<u64>,
}

async fn hugging_face(
    client: &Client,
    api: &str,
    repo: HfRepo<'_>,
    token: Option<&str>,
) -> Result<FilePackage, String> {
    let category = if repo.dataset { "datasets" } else { "models" };
    let api_repo = ["api", category, repo.owner, repo.name];
    let request = |url: Url| {
        let req = client.get(url.clone());
        match token.filter(|_| provider_url(&url, HF)) {
            Some(token) => req.bearer_auth(token),
            None => req,
        }
    };
    let revision = endpoint(
        api,
        &[&api_repo[..], &["revision", &repo.revision]].concat(),
    );
    let commit = json::<HfRevision>(send(request(revision)).await?)
        .await?
        .sha;
    if commit.len() != 40 || !commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("Invalid Hugging Face commit".into());
    }
    let folder = repo.folder.join("/");
    let mut tree = endpoint(api, &[&api_repo[..], &["tree", &commit]].concat());
    if !folder.is_empty() {
        tree.path_segments_mut().unwrap().push(&folder);
    }
    tree.query_pairs_mut()
        .append_pair("recursive", "true")
        .append_pair("expand", "false");
    let mut result = FilePackage {
        name: repo
            .folder
            .last()
            .cloned()
            .unwrap_or_else(|| repo.name.into()),
        ..Default::default()
    };
    let mut next = Some(tree.clone());
    let mut urls = HashSet::new();
    let mut pages = HashSet::new();
    while let Some(page) = next.take() {
        if pages.len() == MAX_PAGES || !pages.insert(page.clone()) {
            result.truncated = true;
            break;
        }
        let response = send(request(page)).await?;
        next = next_link(&response, &tree)?;
        let entries = json::<Vec<HfEntry>>(response).await?;
        result.scanned_pages += 1;
        for row in entries {
            if row.kind != "file" || !safe_relative_path(&row.path) {
                continue;
            }
            let relative = if folder.is_empty() {
                &row.path
            } else if let Some(relative) = row
                .path
                .strip_prefix(&folder)
                .and_then(|rest| rest.strip_prefix('/'))
            {
                relative
            } else {
                continue;
            };
            if !safe_relative_path(relative) || !urls.insert(row.path.clone()) {
                continue;
            }
            if result.files.len() == MAX_FILES {
                result.truncated = true;
                return Ok(result);
            }
            let mut prefix = Vec::new();
            if repo.dataset {
                prefix.push("datasets");
            }
            prefix.extend([repo.owner, repo.name, "resolve", &commit]);
            prefix.extend(row.path.split('/'));
            result.files.push(ListedFile {
                url: endpoint(HF, &prefix).into(),
                relative_path: relative.into(),
                size_bytes: row.lfs.as_ref().and_then(|lfs| lfs.size).or(row.size),
                sha256: row.lfs.as_ref().and_then(|lfs| sha256(&lfs.oid)),
            });
        }
    }
    Ok(result)
}

struct GitHubRelease<'a> {
    owner: &'a str,
    repo: &'a str,
    tag: Option<String>,
}

impl<'a> GitHubRelease<'a> {
    fn parse(parts: &[&'a str]) -> Option<Self> {
        let [owner, repo, "releases", rest @ ..] = parts else {
            return None;
        };
        if !repo_name(owner) || !repo_name(repo) {
            return None;
        }
        let tag = match rest {
            ["latest"] => None,
            ["tag", tag @ ..] if !tag.is_empty() => {
                let tag = percent_encoding::percent_decode_str(&tag.join("/"))
                    .decode_utf8()
                    .ok()?
                    .into_owned();
                if !safe_relative_path(&tag) {
                    return None;
                }
                Some(tag)
            }
            _ => return None,
        };
        Some(Self { owner, repo, tag })
    }
}

#[derive(Deserialize)]
struct Release {
    id: u64,
    tag_name: String,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    size: u64,
    digest: Option<String>,
    browser_download_url: String,
}

async fn github_release(
    client: &Client,
    api: &str,
    source: GitHubRelease<'_>,
) -> Result<FilePackage, String> {
    let prefix = ["repos", source.owner, source.repo, "releases"];
    let suffix = source
        .tag
        .as_deref()
        .map_or_else(|| vec!["latest"], |tag| vec!["tags", tag]);
    let request = |url| {
        client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
    };
    let release: Release =
        json(send(request(endpoint(api, &[&prefix[..], &suffix].concat()))).await?).await?;
    if !safe_relative_path(&release.tag_name) {
        return Err("Invalid GitHub release tag".into());
    }
    let mut assets = endpoint(
        api,
        &[&prefix[..], &[&release.id.to_string(), "assets"]].concat(),
    );
    assets.query_pairs_mut().append_pair("per_page", "100");
    let mut result = FilePackage {
        name: format!("{} {}", source.repo, release.tag_name),
        scanned_pages: 1,
        ..Default::default()
    };
    let mut files = HashSet::new();
    for page in 1..=MAX_PAGES {
        let mut url = assets.clone();
        if page > 1 {
            url.query_pairs_mut().append_pair("page", &page.to_string());
        }
        let response = send(request(url)).await?;
        // The provider can advertise an equivalent numeric repository route. Build each URL locally.
        let more = response
            .headers()
            .get_all(LINK)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .any(|value| value.contains("rel=\"next\"") || value.contains("rel=next"));
        let entries: Vec<ReleaseAsset> = json(response).await?;
        let more = more || entries.len() == 100;
        result.scanned_pages += 1;
        for asset in entries {
            if validate_safe_filename_component(&asset.name).is_err() {
                continue;
            }
            let Ok(url) = Url::parse(&asset.browser_download_url) else {
                continue;
            };
            let expected = format!(
                "/{}/{}/releases/download/{}/{}",
                source.owner, source.repo, release.tag_name, asset.name
            );
            if !provider_url(&url, GITHUB)
                || url.query().is_some()
                || url.fragment().is_some()
                || !percent_encoding::percent_decode_str(url.path())
                    .decode_utf8()
                    .is_ok_and(|path| path.eq_ignore_ascii_case(&expected))
                || !files.insert(url.clone())
            {
                continue;
            }
            if result.files.len() == MAX_FILES {
                result.truncated = true;
                return Ok(result);
            }
            result.files.push(ListedFile {
                url: url.into(),
                relative_path: asset.name,
                size_bytes: Some(asset.size),
                sha256: asset
                    .digest
                    .as_deref()
                    .and_then(|digest| digest.strip_prefix("sha256:"))
                    .and_then(sha256),
            });
        }
        if !more {
            break;
        }
        if page == MAX_PAGES {
            result.truncated = true;
        }
    }
    Ok(result)
}

fn drive_folder_id<'a>(parts: &[&'a str]) -> Option<&'a str> {
    match parts {
        ["drive", "folders", value] | ["drive", "u", _, "folders", value] if id(value) => {
            Some(value)
        }
        _ => None,
    }
}

enum DriveItem<'a> {
    Folder(&'a str),
    File(&'a str),
    Export(&'a str, &'a str, &'a str),
}

fn drive_item<'a>(url: &Url, parts: &[&'a str]) -> Option<DriveItem<'a>> {
    if provider_url(url, DRIVE) {
        if let Some(id) = drive_folder_id(parts) {
            return Some(DriveItem::Folder(id));
        }
        if let ["file", "d", value, "view"] = parts {
            if id(value) {
                return Some(DriveItem::File(value));
            }
        }
    } else if provider_url(url, "https://docs.google.com") {
        if let [kind @ ("document" | "spreadsheets" | "presentation" | "drawings"), "d", value, ..] =
            parts
        {
            if !id(value) {
                return None;
            }
            let format = match *kind {
                "document" => "docx",
                "spreadsheets" => "xlsx",
                "presentation" => "pptx",
                "drawings" => "png",
                _ => return None,
            };
            return Some(DriveItem::Export(value, kind, format));
        }
    }
    None
}

fn drive_name(raw: &str) -> Option<String> {
    sanitize_filename(raw)
        .ok()
        .filter(|name| validate_safe_filename_component(name).is_ok())
}

async fn drive_digests(client: &Client, api: &str, token: &str, files: &mut [ListedFile]) {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Checksums {
        sha256_checksum: Option<String>,
    }

    let lookups = stream::iter(files).for_each_concurrent(8, |file| async move {
        let Ok(url) = Url::parse(&file.url) else {
            return;
        };
        let Some(DriveItem::File(id)) = drive_item(&url, &path(&url)) else {
            return;
        };
        let mut metadata = endpoint(api, &["drive", "v3", "files", id]);
        metadata
            .query_pairs_mut()
            .append_pair("fields", "sha256Checksum")
            .append_pair("supportsAllDrives", "true");
        let mut request = client.get(metadata).bearer_auth(token);
        if let Some((_, key)) = url
            .query_pairs()
            .find(|(name, key)| name == "resourcekey" && self::id(key))
        {
            request = request.header("X-Goog-Drive-Resource-Keys", format!("{id}/{key}"));
        }
        if let Ok(response) = send(request).await {
            if let Ok(checksums) = json::<Checksums>(response).await {
                file.sha256 = checksums.sha256_checksum.as_deref().and_then(sha256);
            }
        }
    });
    // Listing remains usable if metadata is unavailable or the provider is slow.
    let _ = tokio::time::timeout(Duration::from_secs(4), lookups).await;
}

async fn drive_folder(
    client: &Client,
    api: &str,
    folder: &str,
    key: Option<&str>,
) -> Result<FilePackage, String> {
    let mut queue = VecDeque::from([(folder.to_owned(), key.map(str::to_owned), String::new(), 0)]);
    let mut seen = HashSet::from([folder.to_owned()]);
    let mut result = FilePackage {
        name: "Google Drive folder".into(),
        ..Default::default()
    };
    let mut scheduled_folders = 1;
    while let Some((folder, key, prefix, depth)) = queue.pop_front() {
        let mut page = endpoint(api, &["embeddedfolderview"]);
        page.query_pairs_mut().append_pair("id", &folder);
        if let Some(key) = &key {
            page.query_pairs_mut().append_pair("resourcekey", key);
        }
        let response = send(client.get(page)).await;
        let bytes = match response {
            Ok(response) => read_listing(response).await,
            Err(err) => Err(err),
        };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(err) if depth == 0 => return Err(err),
            Err(_) => {
                result.truncated = true;
                continue;
            }
        };
        let html = String::from_utf8_lossy(&bytes);
        let elements = tags(&html);
        if depth == 0 {
            if let Some(name) = elements
                .iter()
                .find(|tag| tag.name == "title")
                .and_then(|tag| drive_name(&tag.text))
            {
                result.name = name.trim_end_matches(" - Google Drive").into();
            } else {
                return Err("Google Drive folder listing was not available".into());
            }
        }
        result.scanned_pages += 1;
        for (index, tag) in elements
            .iter()
            .enumerate()
            .filter(|(_, tag)| tag.name == "a")
        {
            if matches!(
                tag.get("data-mime-type"),
                "application/vnd.google-apps.form"
                    | "application/vnd.google-apps.shortcut"
                    | "application/vnd.google-apps.site"
            ) || tag
                .get("class")
                .split_ascii_whitespace()
                .any(|class| class == "shortcut")
            {
                continue;
            }
            let Ok(url) = endpoint(DRIVE, &[]).join(tag.get("href")) else {
                continue;
            };
            let parts = path(&url);
            let Some(item) = drive_item(&url, &parts) else {
                continue;
            };
            let label = elements[index..]
                .iter()
                .take_while(|node| node.name != "/a")
                .find(|node| {
                    node.get("class")
                        .split_ascii_whitespace()
                        .any(|class| class == "flip-entry-title")
                })
                .map_or(tag.text.as_str(), |node| &node.text);
            let Some(name) = drive_name(if tag.get("aria-label").is_empty() {
                label
            } else {
                tag.get("aria-label")
            }) else {
                continue;
            };
            let key = url
                .query_pairs()
                .find(|(name, value)| name == "resourcekey" && id(value))
                .map(|(_, value)| value.into_owned());
            let asset_id = match item {
                DriveItem::Folder(value)
                | DriveItem::File(value)
                | DriveItem::Export(value, ..) => value,
            };
            if seen.contains(asset_id) {
                continue;
            }
            let mut relative = format!("{prefix}{name}");
            if !safe_relative_path(&relative) {
                continue;
            }
            let mut download = match item {
                DriveItem::Folder(value) => {
                    if depth == 10 || scheduled_folders >= MAX_FOLDERS {
                        result.truncated = true;
                        continue;
                    }
                    seen.insert(value.to_owned());
                    scheduled_folders += 1;
                    queue.push_back((value.to_owned(), key, format!("{relative}/"), depth + 1));
                    continue;
                }
                DriveItem::File(value) => endpoint(DRIVE, &["file", "d", value, "view"]),
                DriveItem::Export(value, kind, format) => {
                    if !name.ends_with(&format!(".{format}")) {
                        relative.push_str(&format!(".{format}"));
                    }
                    if matches!(kind, "presentation" | "drawings") {
                        endpoint(
                            "https://docs.google.com",
                            &[kind, "d", value, "export", format],
                        )
                    } else {
                        let mut download =
                            endpoint("https://docs.google.com", &[kind, "d", value, "export"]);
                        download.query_pairs_mut().append_pair("format", format);
                        download
                    }
                }
            };
            if !safe_relative_path(&relative) {
                continue;
            }
            if result.files.len() == MAX_FILES {
                result.truncated = true;
                return Ok(result);
            }
            if let Some(key) = key {
                download.query_pairs_mut().append_pair("resourcekey", &key);
            }
            seen.insert(asset_id.to_owned());
            result.files.push(ListedFile {
                url: download.into(),
                relative_path: relative,
                size_bytes: None,
                sha256: None,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::listing_client;
    use crate::tests::listing_fixture;
    use serde_json::json;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const HASH: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn hugging_face_pins_commit_pages_tree_and_validates_paths() {
        let (url, requests, _server) = listing_fixture(|path| {
            if path == "/api/datasets/owner/repo/revision/branch%2Fname" {
                return ("200 OK", vec![], json!({"sha":COMMIT}).to_string());
            }
            let expected = format!(
                "/api/datasets/owner/repo/tree/{COMMIT}/folder?recursive=true&expand=false"
            );
            if let Some("?recursive=true&expand=false&cursor=ok") =
                path.strip_prefix(expected.split('?').next().unwrap())
            {
                return (
                    "200 OK",
                    vec![],
                    json!([{"type":"file","path":"folder/deep/another.bin","size":123}])
                        .to_string(),
                );
            }
            assert_eq!(path, expected);
            let link = format!("<{expected}&cursor=ok>; rel=\"next\"");
            let entries = json!([
                {"type":"file","path":"folder/a model.bin","size":99,"lfs":{"oid":HASH,"size":150}},
                {"type":"directory","path":"folder/deep"},
                {"type":"file","path":"folder/../escape.bin"},
                {"type":"file","path":"folder/COM1.zip"},
                {"type":"file","path":"folder/a%2Ff"},
                {"type":"file","path":"other/file.zip"},
                {"type":"file","path":"/folder/absolute"},
                {"type":"file","path":"C:/folder/absolute"}
            ]);
            ("200 OK", vec![("Link", link)], entries.to_string())
        })
        .await;
        let repo = HfRepo::parse(&[
            "datasets",
            "owner",
            "repo",
            "tree",
            "branch%2Fname",
            "folder",
        ])
        .unwrap();
        let result = hugging_face(
            &listing_client(true).unwrap(),
            &url,
            repo,
            Some("fixture-token"),
        )
        .await
        .unwrap();
        assert_eq!(requests().len(), 3);
        assert_eq!(result.files.len(), 2);
        assert_eq!(
            result.files[0],
            ListedFile {
                url: format!("{HF}/datasets/owner/repo/resolve/{COMMIT}/folder/a%20model.bin"),
                relative_path: "a model.bin".into(),
                size_bytes: Some(150),
                sha256: Some(HASH.into()),
            }
        );
        assert_eq!(result.files[1].relative_path, "deep/another.bin");
    }

    #[tokio::test]
    async fn hf_rejects_next_links_outside_the_exact_api_scope() {
        for destination in [
            "https://elsewhere.example/tree?recursive=true",
            "/other?recursive=true",
        ] {
            let (url, requests, _server) = listing_fixture(move |path| {
                if path.ends_with("/revision/main") {
                    return ("200 OK", vec![], json!({"sha":COMMIT}).to_string());
                }
                (
                    "200 OK",
                    vec![("Link", format!("<{destination}>; rel=\"next\""))],
                    "[]".into(),
                )
            })
            .await;
            let repo = HfRepo::parse(&["owner", "repo"]).unwrap();
            let error = hugging_face(&listing_client(true).unwrap(), &url, repo, None)
                .await
                .unwrap_err();
            assert!(error.contains("left the requested API"));
            assert_eq!(requests().len(), 2);
        }
    }

    #[tokio::test]
    async fn github_recovers_assets_and_surfaces_retry_after() {
        let (url, requests, _server) = listing_fixture(|path| match path {
            "/repos/owner/repo/releases/latest" | "/repos/owner/repo/releases/tags/v1" =>
                ("200 OK", vec![], json!({"id":17,"tag_name":"v1"}).to_string()),
            "/repos/owner/repo/releases/17/assets?per_page=100" => (
                "200 OK", vec![("Link", "<https://api.github.com/repositories/123/releases/17/assets?page=2>; rel=\"next\"".into())],
                json!([
                    {"name":"asset.zip","size":17,"digest":format!("sha256:{HASH}"),
                        "browser_download_url":"https://github.com/owner/repo/releases/download/v1/asset.zip"},
                    {"name":"../escape.zip","size":0,"browser_download_url":"https://github.com/owner/repo/releases/download/v1/escape.zip"},
                    {"name":"evil.zip","size":0,"browser_download_url":"https://evil.example/evil.zip"}
                ]).to_string()
            ),
            "/repos/owner/repo/releases/17/assets?per_page=100&page=2" => (
                "200 OK", vec![], json!([{"name":"asset2.zip","size":22,"browser_download_url":"https://github.com/owner/repo/releases/download/v1/asset2.zip"}]).to_string()
            ),
            "/repos/owner/repo/releases/tags/limited" => ("403 Forbidden", vec![("Retry-After", "30".into())], String::new()),
            _ => panic!("unexpected request {path}"),
        }).await;
        let http = listing_client(true).unwrap();
        for input in [
            vec!["owner", "repo", "releases", "latest"],
            vec!["owner", "repo", "releases", "tag", "v1"],
        ] {
            let resolved = github_release(&http, &url, GitHubRelease::parse(&input).unwrap())
                .await
                .unwrap();
            assert_eq!(resolved.files.len(), 2);
            assert_eq!(resolved.files[0].sha256.as_deref(), Some(HASH));
            assert_eq!(resolved.files[1].size_bytes, Some(22));
        }
        let input = ["owner", "repo", "releases", "tag", "limited"];
        let error = github_release(&http, &url, GitHubRelease::parse(&input).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error, "Provider rate limit reached. Retry in 30 seconds.");
        assert_eq!(requests().len(), 7);
    }

    #[tokio::test]
    async fn drive_folder_rebuilds_urls_and_preserves_safe_subfolders() {
        let (url, requests, _server) = listing_fixture(|path| {
            let body = match path {
                "/embeddedfolderview?id=root&resourcekey=key01" => r#"<title>My Package - Google Drive</title>
                    <a href="/drive/folders/subfolder"><div class="flip-entry-title">Sub &amp; one</div></a>
                    <a href="https://drive.google.com/file/d/known/view?untrusted=1">file.zip</a>
                    <a href="https://drive.google.com/file/d/blank/view">../traversal.zip</a>
                    <a href="https://drive.google.com/file/d/bad/view">NUL.pdf</a>
                    <a href="https://docs.google.com/forms/d/form/edit">Form</a>
                    <a href="https://sites.google.com/site/example">Site</a>
                    <a href="/file/d/shortcut/view" data-mime-type="application/vnd.google-apps.shortcut">Shortcut</a>
                    <a href="https://off-site.example/file/d/fake/view">Off host</a>"#,
                "/embeddedfolderview?id=subfolder" => r#"<title>Subfolder</title>
                    <a href="/drive/folders/root">Loop</a><a href="/file/d/nested/view?resourcekey=key02">inside.zip</a>
                    <a href="https://docs.google.com/document/d/doc/edit">Notes</a>"#,
                "/drive/v3/files/known?fields=sha256Checksum&supportsAllDrives=true" => {
                    return ("200 OK", vec![], json!({"sha256Checksum": HASH}).to_string());
                }
                "/drive/v3/files/nested?fields=sha256Checksum&supportsAllDrives=true" => r#"{"sha256Checksum":"invalid"}"#,
                _ => panic!("unexpected request {path}"),
            };
            ("200 OK", vec![], body.into())
        }).await;
        let client = listing_client(true).unwrap();
        let mut resolved = drive_folder(&client, &url, "root", Some("key01"))
            .await
            .unwrap();
        assert_eq!(
            requests(),
            [
                "/embeddedfolderview?id=root&resourcekey=key01",
                "/embeddedfolderview?id=subfolder"
            ]
        );
        assert_eq!(resolved.name, "My Package");
        let files = resolved
            .files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.url.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [
                ("file.zip", "https://drive.google.com/file/d/known/view"),
                (
                    "Sub & one/inside.zip",
                    "https://drive.google.com/file/d/nested/view?resourcekey=key02"
                ),
                (
                    "Sub & one/Notes.docx",
                    "https://docs.google.com/document/d/doc/export?format=docx"
                ),
            ]
        );
        drive_digests(&client, &url, "test-token", &mut resolved.files).await;
        assert_eq!(resolved.files[0].sha256.as_deref(), Some(HASH));
        assert!(resolved.files[1..].iter().all(|file| file.sha256.is_none()));
        assert_eq!(requests().len(), 4);
    }

    #[tokio::test]
    async fn drive_folder_exports_google_drawings_as_png_matching_gdrive_resolver() {
        let (url, _requests, _server) = listing_fixture(|path| {
            let body = match path {
                "/embeddedfolderview?id=drawroot" => {
                    r#"<title>Diagrams - Google Drive</title>
                    <a href="https://docs.google.com/drawings/d/draw01/edit">Architecture</a>
                    <a href="https://docs.google.com/presentation/d/deck01/edit">Slides</a>"#
                }
                _ => panic!("unexpected request {path}"),
            };
            ("200 OK", vec![], body.into())
        })
        .await;
        let client = listing_client(true).unwrap();
        let resolved = drive_folder(&client, &url, "drawroot", None).await.unwrap();
        let files = resolved
            .files
            .iter()
            .map(|file| (file.relative_path.as_str(), file.url.as_str()))
            .collect::<Vec<_>>();
        assert_eq!(
            files,
            [
                (
                    "Architecture.png",
                    "https://docs.google.com/drawings/d/draw01/export/png"
                ),
                (
                    "Slides.pptx",
                    "https://docs.google.com/presentation/d/deck01/export/pptx"
                ),
            ]
        );
        // Existing /export URLs must not be rewritten by gdrive::download_url.
        for file in &resolved.files {
            assert!(
                crate::sites::gdrive::download_url(&Url::parse(&file.url).unwrap()).is_none(),
                "already-exported URL should not be rewritten: {}",
                file.url
            );
        }
    }
}
