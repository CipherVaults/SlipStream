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

use super::{invalid, HelperKind, Installed};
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

fn trusted(url: &url::Url) -> bool {
    url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(
            url.host_str(),
            Some(
                "api.github.com"
                    | "github.com"
                    | "release-assets.githubusercontent.com"
                    | "objects.githubusercontent.com"
                    | "codeberg.org"
                    | "nodejs.org"
            )
        )
}

fn client(kind: HelperKind) -> Result<Client, MediaError> {
    Client::builder()
        .user_agent("SlipStream media helper updater")
        .no_proxy()
        .connect_timeout(Duration::from_secs(12))
        .timeout(Duration::from_secs(240))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 || !trusted(attempt.url()) {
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
        .filter(trusted)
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
    std::str::from_utf8(bytes).ok()?.lines().find_map(|line| {
        let (hash, filename) = line.trim().split_once(char::is_whitespace)?;
        (filename.trim().trim_start_matches('*') == name)
            .then(|| digest(hash))
            .flatten()
    })
}

async fn node_release(client: &Client, kind: HelperKind) -> Result<Release, MediaError> {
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
    let (api, filename, sums, archive) = match kind {
        HelperKind::YtDlp => (
            "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest",
            match (std::env::consts::OS, std::env::consts::ARCH) {
                ("windows", "aarch64") => "yt-dlp_arm64.exe",
                ("windows", _) => "yt-dlp.exe",
                ("macos", _) => "yt-dlp_macos",
                _ => "yt-dlp",
            },
            &["SHA2-256SUMS"][..],
            Archive::Executable,
        ),
        HelperKind::GalleryDl => (
            "https://codeberg.org/api/v1/repos/mikf/gallery-dl/releases/latest",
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
            &[
                "SHA256SUMS",
                "SHA2-256SUMS",
                "checksums.sha256",
                "gallery-dl.sha256",
            ][..],
            Archive::Executable,
        ),
        HelperKind::Ffmpeg => (
            "https://api.github.com/repos/FFmpeg-Builds/FFmpeg-Builds/releases/tags/latest",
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
            &["checksums.sha256"][..],
            Archive::FfmpegZip,
        ),
        HelperKind::Deno | HelperKind::Bun => {
            let (asset, member) = runtime_zip(kind)?;
            let api = if kind == HelperKind::Deno {
                "https://api.github.com/repos/denoland/deno/releases/latest"
            } else {
                // This is the newest Bun version supported by the runtime policy.
                "https://api.github.com/repos/oven-sh/bun/releases/tags/bun-v1.3.14"
            };
            let sums = if kind == HelperKind::Bun {
                &["SHASUMS256.txt"][..]
            } else {
                &[][..]
            };
            (api, asset, sums, Archive::SingleBinaryZip(member.into()))
        }
        HelperKind::Node => unreachable!(),
    };
    let bytes = metadata(&client, kind, api).await?;
    let tag: Tag = serde_json::from_slice(&bytes).map_err(|_| invalid(kind, "release metadata"))?;
    validate_filename(&tag.tag_name)?;
    let asset = tag
        .assets
        .iter()
        .find(|a| a.name == filename)
        .ok_or_else(|| invalid(kind, "platform release asset"))?;
    let published_digest = asset
        .digest
        .as_deref()
        .and_then(|value| digest(value.strip_prefix("sha256:")?));
    let sums_asset = tag.assets.iter().find(|a| sums.contains(&a.name.as_str()));
    let checksum = if let Some(sums) = sums_asset {
        let bytes = metadata(&client, kind, &sums.browser_download_url).await?;
        let hash = checksum(&bytes, filename).ok_or_else(|| invalid(kind, "release SHA-256"))?;
        if published_digest
            .as_ref()
            .is_some_and(|published| published != &hash)
        {
            return Err(invalid(kind, "inconsistent release SHA-256"));
        }
        hash
    } else {
        published_digest.ok_or_else(|| invalid(kind, "release SHA-256"))?
    };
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
        let mut stage = Uninstalled(Some(dir.clone()));
        tokio::fs::create_dir(&dir)
            .await
            .map_err(|error| MediaError::io("stage helper", &dir, error))?;
        let executable = kind.executable();
        let payload = dir.join(if matches!(self.archive, Archive::Executable) {
            &executable
        } else {
            "archive.download"
        });
        self.download(kind, &payload).await?;
        let binaries = if matches!(self.archive, Archive::Executable) {
            [(executable.clone(), self.checksum)].into()
        } else {
            let archive = self.archive;
            let name = executable.clone();
            let root = dir.clone();
            tokio::task::spawn_blocking(move || unpack(kind, archive, &payload, &root, &name))
                .await
                .map_err(|error| update_error(kind, error.to_string()))??
        };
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
                if !entry.is_file() {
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
