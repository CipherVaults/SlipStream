use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};

use reqwest::{Client, Response};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{invalid, verify_binaries, HelperKind, Installed};
use crate::{
    args::validate_filename,
    toolchain::{capture, command},
    MediaError,
};

const MAX_METADATA: usize = 4 * 1024 * 1024;
const MAX_ASSET: u64 = 400 * 1024 * 1024;

pub(super) struct Release {
    revision: String,
    version: String,
    asset: String,
    checksum: String,
    archive: Archive,
}

enum Archive {
    Executable,
    SingleBinaryZip(String),
    NodeTar(String),
    FfmpegZip,
}

#[derive(Deserialize)]
struct Tag {
    tag_name: String,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
}

#[derive(Deserialize)]
struct NodeVersion {
    version: String,
    lts: serde_json::Value,
}

fn update_error(kind: HelperKind, reason: impl Into<String>) -> MediaError {
    MediaError::HelperUpdate {
        tool: kind.name(),
        reason: reason.into(),
    }
}

fn trusted(kind: HelperKind, url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && match kind {
            HelperKind::Node => url.host_str() == Some("nodejs.org"),
            HelperKind::GalleryDl => url.host_str() == Some("codeberg.org"),
            _ => matches!(
                url.host_str(),
                Some(
                    "api.github.com"
                        | "github.com"
                        | "release-assets.githubusercontent.com"
                        | "objects.githubusercontent.com"
                )
            ),
        }
}

fn trusted_redirect(kind: HelperKind, url: &url::Url, hops: usize) -> bool {
    hops < 5 && trusted(kind, url)
}

fn client(kind: HelperKind) -> Result<Client, MediaError> {
    Client::builder()
        .user_agent("SlipStream media helper updater")
        .no_proxy()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(240))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if !trusted_redirect(kind, attempt.url(), attempt.previous().len()) {
                attempt.error("untrusted helper release redirect")
            } else {
                attempt.follow()
            }
        }))
        .build()
        .map_err(|error| update_error(kind, error.to_string()))
}

async fn fetch(client: &Client, kind: HelperKind, raw: &str) -> Result<Response, MediaError> {
    let url = url::Url::parse(raw)
        .ok()
        .filter(|url| trusted(kind, url))
        .ok_or_else(|| invalid(kind, "release URL"))?;
    client
        .get(url)
        .send()
        .await
        .and_then(Response::error_for_status)
        .map_err(|error| update_error(kind, error.without_url().to_string()))
}

async fn metadata(client: &Client, kind: HelperKind, url: &str) -> Result<Vec<u8>, MediaError> {
    let mut response = fetch(client, kind, url).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| update_error(kind, e.without_url().to_string()))?
    {
        if bytes.len() + chunk.len() > MAX_METADATA {
            return Err(invalid(kind, "release metadata size"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

fn digest(value: &str) -> Option<String> {
    (value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
}

fn checksum(bytes: &[u8], name: &str) -> Option<String> {
    let mut found = None;
    for line in std::str::from_utf8(bytes).ok()?.lines() {
        let line = line.trim();
        let entry = line
            .strip_prefix("SHA256 (")
            .and_then(|line| line.split_once(") = "))
            .map(|(file, hash)| (hash, file))
            .or_else(|| line.split_once(char::is_whitespace));
        if let Some((hash, file)) = entry {
            if file.trim().trim_start_matches('*') == name {
                if found.is_some() {
                    return None;
                }
                found = Some(digest(hash)?);
            }
        }
    }
    found
}

async fn node_release(client: &Client, kind: HelperKind) -> Result<Release, MediaError> {
    // Node publishes detached OpenPGP signatures, but SlipStream ships no release
    // keyring. This channel relies on nodejs.org HTTPS and its exact SHASUMS256 entry.
    let bytes = metadata(client, kind, "https://nodejs.org/dist/index.json").await?;
    let index: Vec<NodeVersion> =
        serde_json::from_slice(&bytes).map_err(|_| invalid(kind, "release index"))?;
    let version = index
        .into_iter()
        .filter(|release| release.lts.as_str().is_some())
        .filter_map(|release| Version::parse(release.version.strip_prefix('v')?).ok())
        .filter(|version| version.pre.is_empty() && version >= &crate::jsruntime::NODE_MINIMUM)
        .max()
        .ok_or_else(|| invalid(kind, "supported LTS version"))?;
    let target = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "win-x64",
        ("windows", "aarch64") => "win-arm64",
        ("linux", "x86_64") => "linux-x64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "darwin-x64",
        ("macos", "aarch64") => "darwin-arm64",
        _ => {
            return Err(update_error(
                kind,
                "managed release is unavailable on this platform",
            ))
        }
    };
    let stem = format!("node-v{version}-{target}");
    let (filename, archive) = if cfg!(windows) {
        (
            format!("{stem}.zip"),
            Archive::SingleBinaryZip(format!("{stem}/node.exe")),
        )
    } else {
        (
            format!("{stem}.tar.gz"),
            Archive::NodeTar(format!("{stem}/bin/node")),
        )
    };
    let base = format!("https://nodejs.org/dist/v{version}");
    let bytes = metadata(client, kind, &format!("{base}/SHASUMS256.txt")).await?;
    Ok(Release {
        revision: version.to_string(),
        version: version.to_string(),
        checksum: checksum(&bytes, &filename).ok_or_else(|| invalid(kind, "archive SHA-256"))?,
        asset: format!("{base}/{filename}"),
        archive,
    })
}

fn runtime_zip(kind: HelperKind) -> Result<(&'static str, &'static str), MediaError> {
    use HelperKind::{Bun, Deno};
    let release = match (kind, std::env::consts::OS, std::env::consts::ARCH) {
        (Deno, "windows", "x86_64") => ("deno-x86_64-pc-windows-msvc.zip", "deno.exe"),
        (Deno, "windows", "aarch64") => ("deno-aarch64-pc-windows-msvc.zip", "deno.exe"),
        (Deno, "linux", "x86_64") => ("deno-x86_64-unknown-linux-gnu.zip", "deno"),
        (Deno, "linux", "aarch64") => ("deno-aarch64-unknown-linux-gnu.zip", "deno"),
        (Deno, "macos", "x86_64") => ("deno-x86_64-apple-darwin.zip", "deno"),
        (Deno, "macos", "aarch64") => ("deno-aarch64-apple-darwin.zip", "deno"),
        (Bun, "windows", "x86_64") => (
            "bun-windows-x64-baseline.zip",
            "bun-windows-x64-baseline/bun.exe",
        ),
        (Bun, "windows", "aarch64") => ("bun-windows-aarch64.zip", "bun-windows-aarch64/bun.exe"),
        (Bun, "linux", "x86_64") => ("bun-linux-x64-baseline.zip", "bun-linux-x64-baseline/bun"),
        (Bun, "linux", "aarch64") => ("bun-linux-aarch64.zip", "bun-linux-aarch64/bun"),
        (Bun, "macos", "x86_64") => ("bun-darwin-x64-baseline.zip", "bun-darwin-x64-baseline/bun"),
        (Bun, "macos", "aarch64") => ("bun-darwin-aarch64.zip", "bun-darwin-aarch64/bun"),
        _ => {
            return Err(update_error(
                kind,
                "managed release is unavailable on this platform",
            ))
        }
    };
    Ok(release)
}
pub(super) async fn latest(kind: HelperKind) -> Result<Release, MediaError> {
    let client = client(kind)?;
    if kind == HelperKind::Node {
        return node_release(&client, kind).await;
    }
    let (repository, release, filename, archive) = match kind {
        HelperKind::YtDlp => (
            "yt-dlp/yt-dlp",
            "latest",
            match (std::env::consts::OS, std::env::consts::ARCH) {
                ("windows", "aarch64") => "yt-dlp_arm64.exe",
                ("windows", _) => "yt-dlp.exe",
                ("macos", _) => "yt-dlp_macos",
                _ => "yt-dlp",
            },
            Archive::Executable,
        ),
        HelperKind::GalleryDl => (
            "mikf/gallery-dl",
            "latest",
            match (std::env::consts::OS, std::env::consts::ARCH) {
                ("windows", "x86_64") => "gallery-dl.exe",
                ("linux", "x86_64") => "gallery-dl.bin",
                _ => {
                    return Err(update_error(
                        kind,
                        "managed release is unavailable on this platform",
                    ))
                }
            },
            Archive::Executable,
        ),
        HelperKind::Ffmpeg => (
            "FFmpeg-Builds/FFmpeg-Builds",
            "tags/latest",
            match (std::env::consts::OS, std::env::consts::ARCH) {
                ("windows", "x86_64") => "ffmpeg-master-latest-win64-gpl.zip",
                ("windows", "aarch64") => "ffmpeg-master-latest-winarm64-gpl.zip",
                _ => {
                    return Err(update_error(
                        kind,
                        "managed release is unavailable on this platform",
                    ))
                }
            },
            Archive::FfmpegZip,
        ),
        HelperKind::Deno | HelperKind::Bun => {
            let (asset, member) = runtime_zip(kind)?;
            let (repository, release) = if kind == HelperKind::Deno {
                ("denoland/deno", "latest")
            } else {
                // This is the newest Bun version supported by the runtime policy.
                ("oven-sh/bun", "tags/bun-v1.3.14")
            };
            (
                repository,
                release,
                asset,
                Archive::SingleBinaryZip(member.into()),
            )
        }
        HelperKind::Node => unreachable!(),
    };
    let (api_base, download_base) = if kind == HelperKind::GalleryDl {
        ("https://codeberg.org/api/v1", "https://codeberg.org")
    } else {
        ("https://api.github.com", "https://github.com")
    };
    let api = format!("{api_base}/repos/{repository}/releases/{release}");
    let bytes = metadata(&client, kind, &api).await?;
    let tag = parse_tag(kind, &bytes, release.strip_prefix("tags/"))?;
    let base = format!(
        "{download_base}/{repository}/releases/download/{}",
        tag.tag_name
    );
    let asset = select_asset(kind, &tag, &base, filename)?
        .ok_or_else(|| invalid(kind, "platform release asset"))?;
    let published = asset_digest(kind, asset)?;
    let mut checksum = published.clone();
    let archive_sum = format!("{filename}.sha256sum");
    // GitHub digests are mandatory. Compare every recognized checksum attachment where
    // offered. yt-dlp also publishes a signature and Deno offers attestations; we use
    // the checksums here. Bun v1.3.14 publishes digests without a checksum attachment.
    // Official gallery-dl releases moved to Codeberg, which needs an explicit checksum.
    let manifests: &[&str] = match kind {
        HelperKind::YtDlp => &["SHA2-256SUMS"],
        HelperKind::Ffmpeg => &["checksums.sha256"],
        HelperKind::Deno => &[archive_sum.as_str()],
        HelperKind::Bun => &["SHASUMS256.txt", "SHA256SUMS"],
        HelperKind::GalleryDl => &[
            "SHA256SUMS",
            "SHA2-256SUMS",
            "checksums.sha256",
            "gallery-dl.sha256",
        ],
        HelperKind::Node => unreachable!(),
    };
    let mut manifest_found = false;
    for name in manifests {
        let Some(sums) = select_asset(kind, &tag, &base, name)? else {
            continue;
        };
        let expected = asset_digest(kind, sums)?;
        let bytes = metadata(&client, kind, &sums.browser_download_url).await?;
        if let Some(expected) = expected {
            if hex::encode(Sha256::digest(&bytes)) != expected {
                return Err(invalid(kind, "checksum attachment SHA-256"));
            }
        }
        let hash = select_checksum(kind, checksum.as_deref(), &bytes, filename)?;
        checksum = Some(hash);
        manifest_found = true;
    }
    if kind != HelperKind::Bun && !manifest_found {
        return Err(invalid(kind, "upstream SHA-256 manifest"));
    }
    let checksum = checksum.ok_or_else(|| invalid(kind, "asset SHA-256 digest"))?;
    Ok(Release {
        revision: format!("{}-{}", tag.tag_name, &checksum[..16]),
        version: tag
            .tag_name
            .strip_prefix("bun-")
            .unwrap_or(&tag.tag_name)
            .to_owned(),
        asset: asset.browser_download_url.clone(),
        checksum,
        archive,
    })
}

fn parse_tag(kind: HelperKind, bytes: &[u8], expected: Option<&str>) -> Result<Tag, MediaError> {
    let tag: Tag = serde_json::from_slice(bytes).map_err(|_| invalid(kind, "release metadata"))?;
    validate_filename(&tag.tag_name)?;
    if !tag
        .tag_name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        || expected.is_some_and(|name| name != tag.tag_name)
        || (kind != HelperKind::Ffmpeg
            && numeric_version(tag.tag_name.strip_prefix("bun-").unwrap_or(&tag.tag_name))
                .is_none())
    {
        return Err(invalid(kind, "release tag"));
    }
    Ok(tag)
}

fn select_asset<'a>(
    kind: HelperKind,
    tag: &'a Tag,
    base: &str,
    filename: &str,
) -> Result<Option<&'a Asset>, MediaError> {
    let mut matches = tag.assets.iter().filter(|asset| asset.name == filename);
    let Some(asset) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() || asset.browser_download_url != format!("{base}/{filename}") {
        return Err(invalid(kind, "release asset metadata"));
    }
    Ok(Some(asset))
}

fn asset_digest(kind: HelperKind, asset: &Asset) -> Result<Option<String>, MediaError> {
    match &asset.digest {
        Some(value) => value
            .strip_prefix("sha256:")
            .and_then(digest)
            .map(Some)
            .ok_or_else(|| invalid(kind, "asset SHA-256 digest")),
        None if kind == HelperKind::GalleryDl => Ok(None),
        None => Err(invalid(kind, "asset SHA-256 digest")),
    }
}

fn select_checksum(
    kind: HelperKind,
    published: Option<&str>,
    bytes: &[u8],
    filename: &str,
) -> Result<String, MediaError> {
    let checksum = checksum(bytes, filename)
        .or_else(|| {
            (kind == HelperKind::Deno)
                .then(|| deno_windows_checksum(bytes, filename))
                .flatten()
        })
        .ok_or_else(|| invalid(kind, "release SHA-256"))?;
    if published.is_some_and(|hash| hash != checksum) {
        return Err(invalid(kind, "inconsistent release SHA-256"));
    }
    Ok(checksum)
}

fn deno_windows_checksum(bytes: &[u8], filename: &str) -> Option<String> {
    // Deno's Windows release job writes Get-FileHash | Format-List output.
    let mut algorithm = None;
    let mut hash = None;
    let mut path = None;
    for line in std::str::from_utf8(bytes)
        .ok()?
        .trim_start_matches('\u{feff}')
        .lines()
    {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let target = match key.trim() {
            "Algorithm" => &mut algorithm,
            "Hash" => &mut hash,
            "Path" => &mut path,
            _ => continue,
        };
        if target.replace(value.trim()).is_some() {
            return None;
        }
    }
    (algorithm? == "SHA256" && path?.rsplit(['\\', '/']).next()? == filename)
        .then(|| digest(hash?))
        .flatten()
}

fn numeric_version(raw: &str) -> Option<Vec<u32>> {
    raw.trim()
        .trim_start_matches('v')
        .split_whitespace()
        .next()?
        .split('.')
        .map(|part| part.parse().ok())
        .collect()
}

impl Release {
    pub(super) fn is_newer_than(&self, version: &str, revision: Option<&str>) -> bool {
        if matches!(self.archive, Archive::FfmpegZip) {
            // The upstream snapshot tag stays "latest" while its verified asset is replaced.
            return revision != Some(self.revision.as_str());
        }
        numeric_version(&self.version)
            .zip(numeric_version(version))
            .is_some_and(|(new, installed)| new > installed)
    }

    pub(super) async fn install(
        self,
        kind: HelperKind,
        directory: &Path,
    ) -> Result<Installed, MediaError> {
        let dir = directory.join(format!("{}-{}", self.revision, uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).map_err(|error| MediaError::io("stage helper", &dir, error))?;
        let stage = Uninstalled(Some(dir.clone()));
        let executable = kind.executable();
        let payload = dir.join(if matches!(self.archive, Archive::Executable) {
            &executable
        } else {
            "archive.download"
        });
        self.download(kind, &payload).await?;
        let (mut stage, binaries) = if matches!(self.archive, Archive::Executable) {
            (stage, [(executable.clone(), self.checksum)].into())
        } else {
            let archive = self.archive;
            let name = executable.clone();
            let root = dir.clone();
            // The blocking extractor owns cleanup even if its awaiting task is cancelled.
            tokio::task::spawn_blocking(move || {
                let binaries = unpack(kind, archive, &payload, &root, &name)?;
                Ok::<_, MediaError>((stage, binaries))
            })
            .await
            .map_err(|error| update_error(kind, error.to_string()))??
        };
        verify_binaries(kind, &dir, &binaries).await?;
        let path = dir.join(&executable);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                .await
                .map_err(|error| MediaError::io("make helper executable", &path, error))?;
        }
        let mut cmd = command(&path, kind.name());
        cmd.arg(if kind == HelperKind::Ffmpeg {
            "-version"
        } else {
            "--version"
        });
        let output = capture(cmd, &path, kind.name(), Duration::from_secs(10), 64 * 1024).await?;
        let output = std::str::from_utf8(&output).map_err(|_| invalid(kind, "version"))?;
        let valid = match kind {
            HelperKind::Node | HelperKind::Deno | HelperKind::Bun => {
                use crate::jsruntime::RuntimeKind;
                let runtime = match kind {
                    HelperKind::Node => RuntimeKind::Node,
                    HelperKind::Deno => RuntimeKind::Deno,
                    HelperKind::Bun => RuntimeKind::Bun,
                    _ => unreachable!(),
                };
                crate::jsruntime::parse_runtime_version(runtime, output).is_some_and(|version| {
                    version.to_string() == self.version.trim_start_matches('v')
                })
            }
            HelperKind::Ffmpeg => output.starts_with("ffmpeg version "),
            _ => numeric_version(output)
                .is_some_and(|version| Some(version) == numeric_version(&self.version)),
        };
        if !valid {
            return Err(invalid(kind, "installed release version"));
        }
        if kind == HelperKind::Ffmpeg {
            let probe = dir.join("ffprobe.exe");
            let mut cmd = command(&probe, "ffprobe");
            cmd.arg("-version");
            let output =
                capture(cmd, &probe, "ffprobe", Duration::from_secs(10), 64 * 1024).await?;
            if !output.starts_with(b"ffprobe version ") {
                return Err(invalid(kind, "installed ffprobe release version"));
            }
        }
        verify_binaries(kind, &dir, &binaries).await?;
        let directory = dir
            .file_name()
            .expect("managed directory name")
            .to_string_lossy()
            .into_owned();
        stage.0 = None;
        Ok(Installed {
            directory,
            revision: self.revision,
            version: self.version,
            binaries,
        })
    }

    async fn download(&self, kind: HelperKind, path: &Path) -> Result<(), MediaError> {
        let mut response = fetch(&client(kind)?, kind, &self.asset).await?;
        let mut file = tokio::fs::File::create(path)
            .await
            .map_err(|error| MediaError::io("create helper payload", path, error))?;
        let mut hash = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| update_error(kind, error.without_url().to_string()))?
        {
            size += chunk.len() as u64;
            if size > MAX_ASSET {
                return Err(invalid(kind, "release asset size"));
            }
            hash.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|error| MediaError::io("write helper payload", path, error))?;
        }
        file.sync_all()
            .await
            .map_err(|error| MediaError::io("sync helper payload", path, error))?;
        let actual = hex::encode(hash.finalize());
        if actual != self.checksum {
            return Err(MediaError::ChecksumMismatch {
                tool: kind.name(),
                path: path.to_owned(),
                expected: self.checksum.clone(),
                actual,
            });
        }
        Ok(())
    }
}

struct Uninstalled(Option<PathBuf>);

impl Drop for Uninstalled {
    fn drop(&mut self) {
        if let Some(path) = &self.0 {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

fn unpack(
    kind: HelperKind,
    archive: Archive,
    payload: &Path,
    root: &Path,
    name: &str,
) -> Result<std::collections::HashMap<String, String>, MediaError> {
    let error = |source| MediaError::io("unpack helper archive", payload, source);
    let file = std::fs::File::open(payload).map_err(error)?;
    let mut binaries = std::collections::HashMap::new();
    let mut extract = |entry: &mut dyn io::Read, name: &str, size: u64| -> Result<(), MediaError> {
        validate_filename(name)?;
        if size == 0 || size > MAX_ASSET || binaries.contains_key(name) {
            return Err(invalid(kind, "archive binary"));
        }
        let mut output = std::fs::File::create_new(root.join(name)).map_err(error)?;
        let mut hash = Sha256::new();
        let mut reader = io::Read::take(entry, size + 1);
        let mut buffer = vec![0; 64 * 1024];
        let mut copied = 0;
        loop {
            use io::Write;
            let count = reader.read(&mut buffer).map_err(error)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
            output.write_all(&buffer[..count]).map_err(error)?;
            copied += count as u64;
        }
        if copied != size {
            return Err(invalid(kind, "archive binary size"));
        }
        output.sync_all().map_err(error)?;
        binaries.insert(name.to_owned(), hex::encode(hash.finalize()));
        Ok(())
    };
    let mut required = 1;
    match archive {
        Archive::NodeTar(expected) => {
            let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(file));
            for entry in tar.entries().map_err(error)? {
                let mut entry = entry.map_err(error)?;
                if entry.path().map_err(error)?.as_ref() == Path::new(&expected)
                    && entry.header().entry_type().is_file()
                {
                    let size = entry.size();
                    extract(&mut entry, name, size)?;
                    break;
                }
            }
        }
        Archive::SingleBinaryZip(_) | Archive::FfmpegZip => {
            let mut zip = zip::ZipArchive::new(file).map_err(|_| invalid(kind, "ZIP archive"))?;
            let names: Vec<_> = match archive {
                Archive::SingleBinaryZip(expected) => vec![(expected, name.to_owned())],
                _ => {
                    required = 2;
                    zip.file_names()
                        .filter_map(|path| {
                            let path = path.ok()?;
                            let (_, member) = path.split_once("/bin/")?;
                            matches!(member, "ffmpeg.exe" | "ffprobe.exe")
                                .then(|| (path.to_string(), member.to_owned()))
                        })
                        .collect()
                }
            };
            for (member, name) in names {
                let mut entry = zip
                    .by_name(&member)
                    .map_err(|_| invalid(kind, "archive member"))?;
                if !entry.is_file() || entry.is_symlink() || entry.enclosed_name().is_none() {
                    return Err(invalid(kind, "archive member"));
                }
                let size = entry.size();
                extract(&mut entry, &name, size)?;
            }
        }
        Archive::Executable => unreachable!(),
    }
    if binaries.len() != required {
        return Err(invalid(kind, "archive binaries"));
    }
    std::fs::remove_file(payload).map_err(error)?;
    Ok(binaries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_checksums_match_the_exact_asset() {
        let hash = "a".repeat(64);
        let contents = format!("{hash}  other.exe\n{hash} *yt-dlp.exe\n");
        assert_eq!(checksum(contents.as_bytes(), "yt-dlp.exe"), Some(hash));
        assert!(checksum(contents.as_bytes(), "dlp.exe").is_none());
        assert!(checksum(b"bad  yt-dlp.exe", "yt-dlp.exe").is_none());
    }

    #[test]
    fn rejects_altered_or_missing_release_asset_metadata() {
        let kind = HelperKind::YtDlp;
        let base = "https://github.com/yt-dlp/yt-dlp/releases/download/2026.01.01";
        let mut tag = parse_tag(
            kind,
            br#"{"tag_name":"2026.01.01","assets":[{"name":"yt-dlp.exe","browser_download_url":"https://example.invalid/yt-dlp.exe"}]}"#,
            None,
        )
        .unwrap();
        assert!(select_asset(kind, &tag, base, "yt-dlp.exe").is_err());

        tag.assets[0].browser_download_url = format!("{base}/yt-dlp.exe");
        let asset = select_asset(kind, &tag, base, "yt-dlp.exe")
            .unwrap()
            .unwrap();
        assert!(asset_digest(kind, asset).is_err());
        assert!(select_asset(kind, &tag, base, "other.exe")
            .unwrap()
            .is_none());

        assert!(parse_tag(
            kind,
            br#"{"tag_name":"2026.01.01","assets":[]}"#,
            Some("2026.01.02")
        )
        .is_err());
    }

    #[test]
    fn rejects_digest_mismatch_between_release_and_checksum_manifest() {
        let kind = HelperKind::YtDlp;
        let published = "a".repeat(64);
        let different_digest = "b".repeat(64);
        let manifest = format!("{different_digest} *yt-dlp.exe\n");
        assert!(
            select_checksum(kind, Some(&published), manifest.as_bytes(), "yt-dlp.exe").is_err()
        );
    }

    #[test]
    fn rejects_unexpected_redirect_hosts_and_excess_hops() {
        let github_asset =
            url::Url::parse("https://release-assets.githubusercontent.com/fixture").unwrap();
        let unexpected_host = url::Url::parse("https://example.invalid/fixture").unwrap();
        assert!(trusted_redirect(HelperKind::YtDlp, &github_asset, 1));
        assert!(!trusted_redirect(HelperKind::YtDlp, &github_asset, 5));
        assert!(!trusted_redirect(HelperKind::Node, &github_asset, 1));
        assert!(!trusted_redirect(HelperKind::YtDlp, &unexpected_host, 1));
    }

    #[test]
    fn only_extracts_the_verified_node_archive_member() {
        use std::io::Write;

        let root = std::env::temp_dir().join(format!("slipstream-node-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let _cleanup = Uninstalled(Some(root.clone()));
        let archive = root.join("node.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&archive).unwrap());
        let path = "node-v22.9.0-win-x64/node.exe";
        for (name, bytes) in [
            (path, b"node fixture".as_slice()),
            ("../ignore.exe", b"ignored".as_slice()),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(bytes).unwrap();
        }
        drop(zip.finish().unwrap());
        let files = unpack(
            HelperKind::Node,
            Archive::SingleBinaryZip(path.into()),
            &archive,
            &root,
            "node.exe",
        )
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            files["node.exe"],
            hex::encode(Sha256::digest(b"node fixture"))
        );
        assert_eq!(
            std::fs::read(root.join("node.exe")).unwrap(),
            b"node fixture"
        );
        assert!(!archive.exists());
    }
}
