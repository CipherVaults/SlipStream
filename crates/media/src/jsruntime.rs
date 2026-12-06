use std::{
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant, SystemTime},
};

use semver::Version;
use tokio::io::AsyncReadExt;

use crate::{
    args::sidecar_path,
    toolchain::{canonical_binary, command, spawn_sidecar},
    MediaError,
};

pub const NODE_MINIMUM: Version = Version::new(22, 0, 0);
pub const YOUTUBE_RUNTIME_DIAGNOSTIC: &str =
    "YouTube needs a JavaScript runtime for full format support. Install Deno or Node.js LTS (22 or newer), or select a supported runtime executable.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuntimeKind {
    Deno,
    Node,
    QuickJs,
    Bun,
}

impl RuntimeKind {
    const PRIORITY: [Self; 4] = [Self::Deno, Self::QuickJs, Self::Node, Self::Bun];
    pub(crate) const FAST: [Self; 2] = [Self::Deno, Self::QuickJs];
    pub(crate) const FALLBACK: [Self; 2] = [Self::Node, Self::Bun];

    pub fn ytdlp_name(self) -> &'static str {
        match self {
            Self::Deno => "deno",
            Self::Node => "node",
            Self::QuickJs => "quickjs",
            Self::Bun => "bun",
        }
    }

    fn executable(self) -> String {
        let name = if self == Self::QuickJs {
            "qjs"
        } else {
            self.ytdlp_name()
        };
        format!("{name}{}", env::consts::EXE_SUFFIX)
    }
}

#[derive(Debug, Clone)]
pub struct JsRuntime {
    kind: RuntimeKind,
    path: PathBuf,
    version: Version,
}

impl JsRuntime {
    pub fn kind(&self) -> RuntimeKind {
        self.kind
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn version(&self) -> &Version {
        &self.version
    }

    pub(crate) fn argument(&self) -> Result<std::ffi::OsString, MediaError> {
        let mut argument = std::ffi::OsString::from(format!("{}:", self.kind.ytdlp_name()));
        argument.push(sidecar_path(&self.path)?);
        Ok(argument)
    }
}

fn parse_quickjs(output: &str) -> Option<Version> {
    // Original QuickJS uses date-based versions. QuickJS-NG uses semver.
    let header = output.lines().find(|line| {
        line.starts_with("QuickJS ")
            || line.starts_with("QuickJS-ng ")
            || line.starts_with("QuickJS-NG ")
    })?;
    let token = header.split_whitespace().last()?;
    if let Some((year, rest)) = token.split_once('-') {
        let (month, day) = rest.split_once('-')?;
        let date = chrono::NaiveDate::from_ymd_opt(
            year.parse().ok()?,
            month.parse().ok()?,
            day.parse().ok()?,
        )?;
        return (date >= chrono::NaiveDate::from_ymd_opt(2023, 12, 9)?).then(|| {
            Version::new(
                year.parse().unwrap_or(0),
                month.parse().unwrap_or(0),
                day.parse().unwrap_or(0),
            )
        });
    }
    Version::parse(token.strip_prefix('v').unwrap_or(token)).ok()
}

pub fn parse_runtime_version(kind: RuntimeKind, output: &str) -> Option<Version> {
    let output = output.trim();
    if kind == RuntimeKind::QuickJs {
        return parse_quickjs(output);
    }
    let version = match kind {
        RuntimeKind::Deno => output
            .lines()
            .next()?
            .strip_prefix("deno ")?
            .split_whitespace()
            .next()?,
        RuntimeKind::Node => output.strip_prefix('v')?,
        RuntimeKind::Bun => output.strip_prefix("bun ").unwrap_or(output),
        RuntimeKind::QuickJs => unreachable!(),
    };
    let version = Version::parse(version).ok()?;
    let supported = match kind {
        RuntimeKind::Deno => version >= Version::new(2, 3, 0),
        RuntimeKind::Node => version >= NODE_MINIMUM,
        RuntimeKind::Bun => (Version::new(1, 2, 11)..=Version::new(1, 3, 14)).contains(&version),
        RuntimeKind::QuickJs => unreachable!(),
    };
    (supported && version.pre.is_empty()).then_some(version)
}

pub(crate) async fn read_runtime(path: &Path, expected: Option<RuntimeKind>) -> Option<JsRuntime> {
    let path = canonical_binary("JavaScript runtime", path).await.ok()?;
    let mut cmd = command(&path, "JavaScript runtime");
    cmd.arg("--version");
    let (stdout, stderr, status) = tokio::time::timeout(Duration::from_secs(3), async {
        let mut process = spawn_sidecar(&mut cmd)?;
        let stdout = process.child.stdout.take().expect("piped stdout");
        let stderr = process.child.stderr.take().expect("piped stderr");
        async fn read(pipe: impl AsyncReadExt + Unpin) -> std::io::Result<Vec<u8>> {
            let mut output = Vec::new();
            pipe.take(16 * 1024).read_to_end(&mut output).await?;
            Ok(output)
        }
        tokio::try_join!(read(stdout), read(stderr), process.wait())
    })
    .await
    .ok()?
    .ok()?;
    for kind in expected.as_slice().iter().copied().chain(
        RuntimeKind::PRIORITY
            .into_iter()
            .filter(|_| expected.is_none()),
    ) {
        // Some QuickJS versions print their version in the usage text and exit with an error.
        if !status.success() && kind != RuntimeKind::QuickJs {
            continue;
        }
        if let Some(version) = [&stdout, &stderr]
            .into_iter()
            .find_map(|bytes| parse_runtime_version(kind, std::str::from_utf8(bytes).ok()?))
        {
            return Some(JsRuntime {
                kind,
                path,
                version,
            });
        }
    }
    None
}

const HEALTH_TTL: Duration = Duration::from_secs(300);
type RuntimeIdentity = (PathBuf, RuntimeKind, Option<SystemTime>, u64);
type RuntimeHealth = (Instant, Option<JsRuntime>);
static RUNTIME_HEALTH: LazyLock<Mutex<HashMap<RuntimeIdentity, RuntimeHealth>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn runtime_identity(path: &Path, kind: RuntimeKind) -> Option<RuntimeIdentity> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((
        path.to_owned(),
        kind,
        metadata.modified().ok(),
        metadata.len(),
    ))
}

fn cache_health(key: RuntimeIdentity, runtime: Option<JsRuntime>) {
    let mut cache = RUNTIME_HEALTH.lock().unwrap();
    cache.retain(|_, (checked, _)| checked.elapsed() < HEALTH_TTL);
    if cache.len() >= 128 {
        cache.clear();
    }
    cache.insert(key, (Instant::now(), runtime));
}

pub(crate) fn record_automatic_failure(runtime: &JsRuntime, error: &MediaError) {
    if matches!(error, MediaError::Timeout { .. }) || is_runtime_error(error) {
        if let Some(key) = runtime_identity(runtime.path(), runtime.kind()) {
            cache_health(key, None);
        }
    }
}

pub(crate) fn is_runtime_error(error: &MediaError) -> bool {
    let MediaError::ToolFailed {
        tool: "yt-dlp",
        stderr,
        ..
    } = error
    else {
        return false;
    };
    let stderr = stderr.to_ascii_lowercase();
    [
        "javascript runtime",
        "js runtime",
        "js challenge",
        "n challenge",
        "n-challenge",
        "nsig extraction",
        "signature extraction",
        "extract signature",
        "yt_dlp_ejs",
        "only images are available",
    ]
    .iter()
    .any(|message| stderr.contains(message))
}

async fn read_automatic(path: &Path, kind: RuntimeKind) -> Option<JsRuntime> {
    let path = canonical_binary("JavaScript runtime", path).await.ok()?;
    let key = runtime_identity(&path, kind)?;
    if let Some((checked, runtime)) = RUNTIME_HEALTH.lock().unwrap().get(&key) {
        if checked.elapsed() < HEALTH_TTL {
            return runtime.clone();
        }
    }
    let runtime = read_runtime(&path, Some(kind)).await;
    cache_health(key, runtime.clone());
    runtime
}

pub(crate) fn runtime_directories() -> Vec<PathBuf> {
    let mut directories: Vec<_> = env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        .filter(|dir| dir.is_absolute())
        .collect();
    for (variable, relative) in [
        ("ProgramFiles", "nodejs"),
        ("ProgramFiles(x86)", "nodejs"),
        ("LOCALAPPDATA", "Programs/nodejs"),
        ("LOCALAPPDATA", "Microsoft/WinGet/Links"),
        ("APPDATA", "nvm"),
        ("NVM_SYMLINK", ""),
        ("VOLTA_HOME", "bin"),
        ("USERPROFILE", ".volta/bin"),
        ("USERPROFILE", ".deno/bin"),
        ("USERPROFILE", ".bun/bin"),
        ("USERPROFILE", "scoop/shims"),
        ("DENO_INSTALL", "bin"),
        ("BUN_INSTALL", "bin"),
    ] {
        if let Some(base) = env::var_os(variable)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
        {
            directories.push(if relative.is_empty() {
                base
            } else {
                base.join(relative)
            });
        }
    }
    let nvm: Vec<_> = [
        env::var_os("NVM_HOME").map(PathBuf::from),
        env::var_os("APPDATA").map(|path| PathBuf::from(path).join("nvm")),
    ]
    .into_iter()
    .flatten()
    .filter(|path| path.is_absolute())
    .flat_map(|path| std::fs::read_dir(path).into_iter().flatten().flatten())
    .filter_map(|entry| {
        let version = entry.file_name();
        let version = Version::parse(version.to_str()?.strip_prefix('v')?).ok()?;
        Some((version, entry.path()))
    })
    .collect();
    let mut nvm = nvm;
    nvm.sort_by(|a, b| b.0.cmp(&a.0));
    directories.extend(nvm.into_iter().map(|(_, path)| path));
    directories
}

pub async fn discover(custom: Option<&Path>, managed_node: Option<&Path>) -> Option<JsRuntime> {
    if let Some(path) = custom.filter(|path| path.is_absolute()) {
        if let Some(runtime) = read_runtime(path, None).await {
            return Some(runtime);
        }
    }
    let managed = managed_node.map(|path| (RuntimeKind::Node, path.to_owned()));
    discover_with_managed(
        &RuntimeKind::PRIORITY,
        managed.as_slice(),
        &runtime_directories(),
    )
    .await
}

pub(crate) async fn discover_with_managed(
    kinds: &[RuntimeKind],
    managed: &[(RuntimeKind, PathBuf)],
    directories: &[PathBuf],
) -> Option<JsRuntime> {
    for &kind in kinds {
        let mut paths = Vec::new();
        paths.extend(
            managed
                .iter()
                .filter(|(candidate, _)| *candidate == kind)
                .map(|(_, path)| path.clone()),
        );
        paths.extend(directories.iter().map(|dir| dir.join(kind.executable())));
        let mut seen = std::collections::HashSet::new();
        for path in paths {
            if seen.insert(path.clone()) && path.is_file() {
                if let Some(runtime) = read_automatic(&path, kind).await {
                    return Some(runtime);
                }
            }
        }
    }
    None
}

/// Find a supported installed version of each runtime for which status is shown.
pub async fn installed_runtimes(custom: Option<&Path>) -> Vec<JsRuntime> {
    let configured = match custom.filter(|path| path.is_absolute()) {
        Some(path) => read_runtime(path, None).await,
        None => None,
    };
    let dirs = runtime_directories();
    let mut runtimes = Vec::new();
    for kind in RuntimeKind::PRIORITY {
        if let Some(runtime) = configured.as_ref().filter(|runtime| runtime.kind == kind) {
            runtimes.push(runtime.clone());
            continue;
        }
        for dir in &dirs {
            let path = dir.join(kind.executable());
            if path.is_file() {
                if let Some(runtime) = read_runtime(&path, Some(kind)).await {
                    runtimes.push(runtime);
                    break;
                }
            }
        }
    }
    runtimes
}

pub async fn install_managed_node(
    tools_dir: &Path,
) -> Result<crate::autoupdate::HelperLease, MediaError> {
    crate::autoupdate::HelperStore::new(tools_dir)?
        .ensure(crate::autoupdate::HelperKind::Node, true)
        .await?
        .ok_or(MediaError::MissingTool { tool: "node" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validates_a_custom_runtime_by_running_its_version_command() {
        let tool = crate::test_support::RetryTool::build().await;
        let version = tool.root.join("runtime-version.txt");
        std::fs::write(&version, "v21.9.0").unwrap();
        assert!(read_runtime(&tool.executable(), Some(RuntimeKind::Node))
            .await
            .is_none());
        std::fs::write(&version, "v22.3.0").unwrap();
        let runtime = read_runtime(&tool.executable(), Some(RuntimeKind::Node))
            .await
            .unwrap();
        assert_eq!(runtime.kind(), RuntimeKind::Node);
        assert_eq!(runtime.version(), &Version::new(22, 3, 0));
    }

    #[test]
    fn parses_runtime_identity_and_version_floors() {
        assert!(parse_runtime_version(RuntimeKind::Node, "v21.9.0").is_none());
        assert!(parse_runtime_version(RuntimeKind::Node, "v22.0.0-rc.1").is_none());
        assert_eq!(
            parse_runtime_version(RuntimeKind::Node, "v22.0.0\r\n"),
            Some(NODE_MINIMUM)
        );
        assert!(parse_runtime_version(RuntimeKind::Node, "deno 22.0.0").is_none());
        assert!(parse_runtime_version(RuntimeKind::Deno, "deno 2.3.1 (stable)\nv8 123").is_some());
        assert!(parse_runtime_version(RuntimeKind::QuickJs, "QuickJS version 2023-12-9").is_some());
        assert!(parse_runtime_version(RuntimeKind::QuickJs, "QuickJS-ng 0.12.0").is_some());
        assert!(parse_runtime_version(RuntimeKind::QuickJs, "QuickJS-ng version 0.12.0").is_some());
        assert!(parse_runtime_version(RuntimeKind::Bun, "1.3.14").is_some());
        assert!(parse_runtime_version(RuntimeKind::Bun, "1.3.15").is_none());
    }

    #[test]
    fn builds_runtime_as_a_single_path_argument() {
        let runtime = JsRuntime {
            kind: RuntimeKind::Node,
            path: env::current_dir()
                .unwrap()
                .join("runtime directory")
                .join("node.exe"),
            version: NODE_MINIMUM,
        };
        let args = crate::BuildYtDlpArgs::probe(false)
            .js_runtime(&runtime)
            .unwrap()
            .build("https://www.youtube.com/watch?v=sample")
            .unwrap();
        assert!(args
            .windows(2)
            .any(|pair| pair[0] == "--js-runtimes" && pair[1] == runtime.argument().unwrap()));
        assert_eq!(args[args.len() - 2], "--");
    }
}
