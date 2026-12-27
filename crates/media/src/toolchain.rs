use std::{
    env,
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};

use sha2::{Digest, Sha256};
use slipstream_protocol::AppSettings;
use tokio::{
    fs,
    io::{AsyncRead, AsyncReadExt},
    process::{Child, Command},
};

use crate::{
    args::{is_youtube_url, validate_local_path},
    autoupdate::{HelperKind, HelperLease, HelperStore},
    jsruntime::{self, JsRuntime, RuntimeKind},
    MediaError,
};

#[cfg(windows)]
mod windows_job;

#[derive(Debug, Clone, Default)]
pub struct ToolchainConfig {
    pub ytdlp_path: Option<PathBuf>,
    pub ffmpeg_path: Option<PathBuf>,
    pub ffprobe_path: Option<PathBuf>,
    pub expected_ytdlp_sha256: Option<String>,
    pub expected_ffmpeg_sha256: Option<String>,
    pub expected_ffprobe_sha256: Option<String>,
}

impl From<&AppSettings> for ToolchainConfig {
    fn from(settings: &AppSettings) -> Self {
        Self {
            ytdlp_path: settings.ytdlp_path.as_ref().map(PathBuf::from),
            ffmpeg_path: settings.ffmpeg_path.as_ref().map(PathBuf::from),
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResolvedBinary {
    pub path: PathBuf,
    pub version: String,
    /// Verified digest, or an empty string when no checksum was pinned.
    pub sha256: String,
}

#[derive(Debug, Clone)]
pub struct MediaToolchain {
    ytdlp: Option<ResolvedBinary>,
    ffmpeg: ResolvedBinary,
    ffprobe: Option<ResolvedBinary>,
    managed: Option<HelperStore>,
    runtime_path: Option<PathBuf>,
    gallery_path: Option<PathBuf>,
    auto_update: bool,
    custom_ytdlp: bool,
    custom_ffmpeg: bool,
}

impl MediaToolchain {
    pub async fn discover(config: impl Into<ToolchainConfig>) -> Result<Self, MediaError> {
        let config = config.into();
        let (ytdlp, (ffmpeg, ffprobe)) =
            tokio::try_join!(resolve_ytdlp(&config), resolve_ffmpeg_tools(&config))?;
        Ok(Self {
            ytdlp: Some(ytdlp),
            ffmpeg,
            ffprobe,
            managed: None,
            runtime_path: None,
            gallery_path: None,
            auto_update: false,
            custom_ytdlp: false,
            custom_ffmpeg: false,
        })
    }

    pub async fn discover_ffmpeg_only(
        config: impl Into<ToolchainConfig>,
    ) -> Result<Self, MediaError> {
        let (ffmpeg, ffprobe) = resolve_ffmpeg_tools(&config.into()).await?;
        Ok(Self {
            ytdlp: None,
            ffmpeg,
            ffprobe,
            managed: None,
            runtime_path: None,
            gallery_path: None,
            auto_update: false,
            custom_ytdlp: false,
            custom_ffmpeg: false,
        })
    }

    /// Resolve the versioned helpers when the application's regular tools are unavailable.
    pub async fn discover_managed(
        settings: AppSettings,
        store: HelperStore,
    ) -> Result<Self, MediaError> {
        if settings.ytdlp_path.is_some() || settings.ffmpeg_path.is_some() {
            return Err(MediaError::argument(
                "managed helper discovery",
                "an explicit tool path is configured",
            ));
        }
        let helpers = &store;
        let auto = settings.update_mode == slipstream_protocol::UpdateMode::Auto;
        let get = |kind: HelperKind| async move {
            if let Some(lease) = helpers.acquire(kind).await? {
                return Ok(lease);
            }
            helpers
                .ensure(kind, auto)
                .await?
                .ok_or(MediaError::MissingTool { tool: kind.name() })
        };
        let (ytdlp, ffmpeg) = tokio::try_join!(get(HelperKind::YtDlp), get(HelperKind::Ffmpeg))?;
        let tools = Self {
            ytdlp: Some(ytdlp.resolved()),
            ffmpeg: ffmpeg.resolved(),
            ffprobe: managed_ffprobe(&ffmpeg),
            managed: None,
            runtime_path: None,
            gallery_path: None,
            auto_update: false,
            custom_ytdlp: false,
            custom_ffmpeg: false,
        };
        Ok(tools.with_helper_settings(&settings, Some(store)))
    }

    /// Combines independently discovered yt-dlp and FFmpeg tools.
    pub fn with_ytdlp(mut self, binary: ResolvedBinary) -> Self {
        self.ytdlp = Some(binary);
        self
    }

    pub fn ytdlp(&self) -> Option<&ResolvedBinary> {
        self.ytdlp.as_ref()
    }

    pub fn ffmpeg(&self) -> &ResolvedBinary {
        &self.ffmpeg
    }

    pub fn ffprobe(&self) -> Option<&ResolvedBinary> {
        self.ffprobe.as_ref()
    }

    pub fn with_helper_settings(
        mut self,
        config: &AppSettings,
        store: Option<HelperStore>,
    ) -> Self {
        self.managed = store;
        self.runtime_path = config
            .media_power
            .js_runtime_path
            .as_ref()
            .map(PathBuf::from);
        self.gallery_path = config
            .media_power
            .gallery_dl_path
            .as_ref()
            .map(PathBuf::from);
        self.auto_update = config.media_power.auto_update_helpers;
        self.custom_ytdlp = config.ytdlp_path.is_some();
        self.custom_ffmpeg = config.ffmpeg_path.is_some();
        self
    }

    pub(crate) async fn for_job(&self) -> Result<(Self, Vec<HelperLease>), MediaError> {
        let mut tools = self.clone();
        let mut leases = Vec::new();
        if let Some(store) = &self.managed {
            if !self.custom_ytdlp {
                if let Some(lease) = store.acquire(HelperKind::YtDlp).await? {
                    tools.ytdlp = Some(lease.resolved());
                    leases.push(lease);
                }
            }
            if !self.custom_ffmpeg {
                if let Some(lease) = store.acquire(HelperKind::Ffmpeg).await? {
                    tools.ffprobe = managed_ffprobe(&lease);
                    tools.ffmpeg = lease.resolved();
                    if self.auto_update {
                        store.check_in_background(HelperKind::Ffmpeg);
                    }
                    leases.push(lease);
                }
            }
        }
        Ok((tools, leases))
    }

    pub(crate) async fn update_ytdlp(
        &self,
        previous: &ResolvedBinary,
    ) -> Result<Option<HelperLease>, MediaError> {
        if !self.auto_update || self.custom_ytdlp {
            return Ok(None);
        }
        let Some(store) = &self.managed else {
            return Ok(None);
        };
        Ok(store
            .ensure_newer_than(HelperKind::YtDlp, true, Some(&previous.version))
            .await?
            .filter(|lease| lease.path() != previous.path && lease.version() != previous.version))
    }

    pub(crate) async fn extraction_runtime(
        &self,
        url: &str,
    ) -> Result<ExtractionRuntime<'_>, MediaError> {
        ExtractionRuntime::new(
            url,
            self.runtime_path.as_deref(),
            self.managed.as_ref(),
            self.auto_update,
        )
        .await
    }

    pub(crate) fn gallery_config(&self) -> (Option<&Path>, Option<&HelperStore>, bool) {
        (
            self.gallery_path.as_deref(),
            self.managed.as_ref(),
            self.auto_update,
        )
    }

    pub(crate) fn require_ytdlp(&self) -> Result<&ResolvedBinary, MediaError> {
        self.ytdlp()
            .ok_or(MediaError::MissingTool { tool: YTDLP.name })
    }

    /// Returns `true` when FFmpeg is managed by SlipStream's [`HelperStore`]
    /// rather than a custom user-configured binary path.
    pub fn is_managed_ffmpeg(&self) -> bool {
        !self.custom_ffmpeg && self.managed.is_some()
    }

    /// Returns `true` when the resolved FFmpeg executable is missing on disk
    /// (for example, after antivirus quarantine).
    pub fn ffmpeg_binary_missing(&self) -> bool {
        !self.ffmpeg.path.is_file()
    }

    /// Attempts a single hash-verified self-repair reinstall of the managed
    /// `ffmpeg` helper if it is missing on disk. Returns an updated toolchain
    /// and its lease on success, or `Ok(None)` if FFmpeg is custom-configured
    /// or no managed store is attached.
    pub async fn repair_managed_ffmpeg(&self) -> Result<Option<(Self, HelperLease)>, MediaError> {
        if self.custom_ffmpeg {
            return Ok(None);
        }
        let Some(store) = &self.managed else {
            return Ok(None);
        };
        tracing::warn!(
            path = %self.ffmpeg.path.display(),
            "managed ffmpeg binary is missing; triggering hash-verified self-repair reinstall"
        );
        let Some(lease) = store.repair(HelperKind::Ffmpeg).await? else {
            return Ok(None);
        };
        let mut repaired = self.clone();
        repaired.ffprobe = managed_ffprobe(&lease);
        repaired.ffmpeg = lease.resolved();
        Ok(Some((repaired, lease)))
    }
}

fn managed_ffprobe(lease: &HelperLease) -> Option<ResolvedBinary> {
    lease
        .sibling(&FFPROBE.executable())
        .map(|path| ResolvedBinary {
            path,
            version: lease.version().into(),
            sha256: String::new(),
        })
}

pub(crate) struct ExtractionRuntime<'a> {
    runtime: Option<JsRuntime>,
    lease: Option<HelperLease>,
    store: Option<&'a HelperStore>,
    directories: Vec<PathBuf>,
    auto_update: bool,
    youtube: bool,
    explicit: bool,
    tried_fallback: bool,
}

impl<'a> ExtractionRuntime<'a> {
    pub(crate) async fn new(
        url: &str,
        custom: Option<&Path>,
        store: Option<&'a HelperStore>,
        auto_update: bool,
    ) -> Result<Self, MediaError> {
        let youtube = is_youtube_url(url);
        let directories = if youtube && custom.is_none() {
            jsruntime::runtime_directories()
        } else {
            Vec::new()
        };
        Self::with_directories(youtube, custom, store, auto_update, directories).await
    }

    pub(crate) async fn with_directories(
        youtube: bool,
        custom: Option<&Path>,
        store: Option<&'a HelperStore>,
        auto_update: bool,
        directories: Vec<PathBuf>,
    ) -> Result<Self, MediaError> {
        let (runtime, lease) = match (youtube, custom) {
            (false, _) => (None, None),
            (true, Some(path)) => {
                let runtime = jsruntime::read_runtime(path, None).await.ok_or_else(|| {
                    MediaError::argument(
                        "JavaScript runtime",
                        "the configured executable is not a supported runtime",
                    )
                })?;
                (Some(runtime), None)
            }
            (true, None) => {
                resolve_js_runtime(&RuntimeKind::FAST, store, auto_update, false, &directories)
                    .await
            }
        };
        Ok(Self {
            runtime,
            lease,
            store,
            directories,
            auto_update,
            youtube,
            explicit: custom.is_some(),
            tried_fallback: false,
        })
    }

    pub(crate) fn selected(&self) -> Option<&JsRuntime> {
        self.runtime.as_ref()
    }

    pub(crate) fn needs_fallback(&self) -> bool {
        self.youtube && !self.explicit && !self.tried_fallback
    }

    pub(crate) async fn enable_fallback(&mut self) -> bool {
        if !self.needs_fallback() {
            return false;
        }
        self.tried_fallback = true;
        let (runtime, lease) = resolve_js_runtime(
            &RuntimeKind::FALLBACK,
            self.store,
            self.auto_update,
            self.auto_update,
            &self.directories,
        )
        .await;
        if let Some(runtime) = runtime {
            self.runtime = Some(runtime);
            self.lease = lease;
            return true;
        }
        false
    }

    pub(crate) fn startup_timeout(&self) -> Option<Duration> {
        (!self.explicit
            && self
                .selected()
                .is_some_and(|runtime| RuntimeKind::FALLBACK.contains(&runtime.kind())))
        .then_some(Duration::from_secs(18))
    }

    pub(crate) fn record_failure(&self, error: &MediaError) {
        if let Some(runtime) = self.selected().filter(|_| !self.explicit) {
            jsruntime::record_automatic_failure(runtime, error);
        }
    }
}

async fn resolve_js_runtime(
    kinds: &[RuntimeKind],
    store: Option<&HelperStore>,
    auto_update: bool,
    install_if_missing: bool,
    directories: &[PathBuf],
) -> (Option<JsRuntime>, Option<HelperLease>) {
    let mut leases = Vec::new();
    if let Some(store) = store {
        for (runtime, kind) in [
            (RuntimeKind::Deno, HelperKind::Deno),
            (RuntimeKind::Node, HelperKind::Node),
            (RuntimeKind::Bun, HelperKind::Bun),
        ] {
            if !kinds.contains(&runtime) {
                continue;
            }
            if let Ok(Some(lease)) = store.acquire(kind).await {
                if auto_update {
                    store.check_in_background(kind);
                }
                leases.push((runtime, lease));
            }
        }
    }
    let paths: Vec<_> = leases
        .iter()
        .map(|(runtime, lease)| (*runtime, lease.path()))
        .collect();
    let runtime = jsruntime::discover_with_managed(kinds, &paths, directories).await;
    if runtime.is_some()
        || !install_if_missing
        || leases.iter().any(|(kind, _)| *kind == RuntimeKind::Node)
    {
        let managed = runtime.as_ref().and_then(|selected| {
            leases
                .into_iter()
                .find_map(|(_, lease)| (lease.path() == selected.path()).then_some(lease))
        });
        return (runtime, managed);
    }
    drop(leases);
    if let Some(store) = store {
        match store.ensure(HelperKind::Node, true).await {
            Ok(Some(lease)) => {
                let runtime = jsruntime::discover_with_managed(
                    kinds,
                    &[(RuntimeKind::Node, lease.path())],
                    directories,
                )
                .await;
                return (runtime, Some(lease));
            }
            Err(error) => tracing::warn!(%error, "managed Node.js LTS is unavailable"),
            Ok(None) => {}
        }
    }
    (None, None)
}

pub async fn discover_gallery_dl(
    path: Option<&Path>,
    expected_sha256: Option<&str>,
) -> Result<ResolvedBinary, MediaError> {
    resolve(GALLERY_DL, path, None, expected_sha256)
        .await?
        .ok_or(MediaError::BinaryNotFound {
            tool: GALLERY_DL.name,
        })
}

/// Resolves yt-dlp without looking up FFmpeg or FFprobe.
pub async fn discover_ytdlp_only(
    config: impl Into<ToolchainConfig>,
) -> Result<ResolvedBinary, MediaError> {
    resolve_ytdlp(&config.into()).await
}

/// Minimum supported `yt-dlp` release date (`YYYY.MM.DD`) for custom
/// user-supplied `yt-dlp` executables.
pub const MIN_CUSTOM_YTDLP_VERSION: (u32, u32, u32) = (2024, 1, 1);

/// Parses a `yt-dlp` calendar version string (`YYYY.MM.DD` with optional
/// leading `v` or trailing revision/suffix).
pub fn parse_ytdlp_calver(version: &str) -> Option<(u32, u32, u32)> {
    let trimmed = version.trim().trim_start_matches(['v', 'V']);
    let core = trimmed
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()?;
    let mut parts = core.split('.');
    let year: u32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if (2000..=2999).contains(&year) && (1..=12).contains(&month) && (1..=31).contains(&day) {
        Some((year, month, day))
    } else {
        None
    }
}

/// Validates that a custom user-supplied `yt-dlp` version is not older than
/// `2024.01.01`, returning a clear actionable error for stale versions.
pub fn validate_custom_ytdlp_version(version: &str) -> Result<(), MediaError> {
    if let Some(parsed) = parse_ytdlp_calver(version) {
        if parsed < MIN_CUSTOM_YTDLP_VERSION {
            return Err(MediaError::RuntimeDiagnostic(format!(
                "Your custom yt-dlp version ({version}) is too old and incompatible with SlipStream (minimum supported is 2024.01.01). Update your yt-dlp binary or clear the custom path in Settings to use SlipStream's managed yt-dlp."
            )));
        }
    }
    Ok(())
}

async fn resolve_ytdlp(config: &ToolchainConfig) -> Result<ResolvedBinary, MediaError> {
    let resolved = resolve(
        YTDLP,
        config.ytdlp_path.as_deref(),
        None,
        config.expected_ytdlp_sha256.as_deref(),
    )
    .await?
    .ok_or(MediaError::BinaryNotFound { tool: YTDLP.name })?;
    if config.ytdlp_path.is_some() {
        validate_custom_ytdlp_version(&resolved.version)?;
    }
    Ok(resolved)
}

async fn resolve_ffmpeg_tools(
    config: &ToolchainConfig,
) -> Result<(ResolvedBinary, Option<ResolvedBinary>), MediaError> {
    let expected_ffmpeg = config.expected_ffmpeg_sha256.as_deref();
    let ffmpeg_path = resolve_path(FFMPEG, config.ffmpeg_path.as_deref(), None, expected_ffmpeg)
        .await?
        .ok_or(MediaError::BinaryNotFound { tool: FFMPEG.name })?;
    // A custom FFmpeg may have FFprobe beside its canonical executable.
    let sibling = config
        .ffmpeg_path
        .as_ref()
        .and_then(|_| ffmpeg_path.parent());
    let expected_ffprobe = config.expected_ffprobe_sha256.as_deref();
    let (ffmpeg, ffprobe) = tokio::try_join!(
        inspect_binary(FFMPEG, &ffmpeg_path, expected_ffmpeg),
        resolve(
            FFPROBE,
            config.ffprobe_path.as_deref(),
            sibling,
            expected_ffprobe
        ),
    )?;
    if ffprobe.is_none() && expected_ffprobe.is_some() {
        return Err(MediaError::BinaryNotFound { tool: FFPROBE.name });
    }
    Ok((ffmpeg, ffprobe))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Tool {
    name: &'static str,
    version_flag: &'static str,
}

impl Tool {
    fn executable(self) -> String {
        format!("{}{}", self.name, env::consts::EXE_SUFFIX)
    }
}

const YTDLP: Tool = Tool {
    name: "yt-dlp",
    version_flag: "--version",
};
const FFMPEG: Tool = Tool {
    name: "ffmpeg",
    version_flag: "-version",
};
const FFPROBE: Tool = Tool {
    name: "ffprobe",
    version_flag: "-version",
};
const GALLERY_DL: Tool = Tool {
    name: "gallery-dl",
    version_flag: "--version",
};

async fn resolve(
    tool: Tool,
    configured: Option<&Path>,
    sibling: Option<&Path>,
    expected_sha256: Option<&str>,
) -> Result<Option<ResolvedBinary>, MediaError> {
    let Some(path) = resolve_path(tool, configured, sibling, expected_sha256).await? else {
        return Ok(None);
    };
    inspect_binary(tool, &path, expected_sha256).await.map(Some)
}

async fn resolve_path(
    tool: Tool,
    configured: Option<&Path>,
    sibling: Option<&Path>,
    expected_sha256: Option<&str>,
) -> Result<Option<PathBuf>, MediaError> {
    if let Some(expected) = expected_sha256 {
        validate_checksum(tool.name, expected)?;
    }
    let candidate = match configured {
        Some(path) => path.to_owned(),
        None => {
            let exe = tool.executable();
            let sibling = sibling
                .map(|dir| dir.join(&exe))
                .filter(|path| path.is_file());
            let Some(path) = sibling.or_else(|| search_path(&exe)) else {
                return Ok(None);
            };
            path
        }
    };
    canonical_binary(tool.name, &candidate).await.map(Some)
}

async fn inspect_binary(
    tool: Tool,
    path: &Path,
    expected_sha256: Option<&str>,
) -> Result<ResolvedBinary, MediaError> {
    let sha256 = verify_sha256(tool.name, path, expected_sha256).await?;
    let mut cmd = command(path, tool.name);
    cmd.arg(tool.version_flag);
    // Cold-starting a bundled executable can take longer while Windows scans it.
    let output = capture(cmd, path, tool.name, Duration::from_secs(20), 64 * 1024).await?;
    let version = String::from_utf8_lossy(&output)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .ok_or(MediaError::InvalidToolOutput {
            tool: tool.name,
            kind: "version",
        })?
        .to_owned();
    if tool == GALLERY_DL && semver::Version::parse(&version).is_err() {
        return Err(MediaError::InvalidToolOutput {
            tool: tool.name,
            kind: "version",
        });
    }
    Ok(ResolvedBinary {
        path: path.to_owned(),
        version,
        sha256,
    })
}

fn search_path(executable: &str) -> Option<PathBuf> {
    env::var_os("PATH")
        .iter()
        .flat_map(env::split_paths)
        // Relative and empty entries would search the working directory.
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(executable))
        .find(|path| path.is_file())
}

pub(crate) async fn canonical_binary(
    tool: &'static str,
    path: &Path,
) -> Result<PathBuf, MediaError> {
    let invalid = |path: &Path, reason| MediaError::InvalidBinary {
        tool,
        path: path.to_owned(),
        reason,
    };
    if path.as_os_str().is_empty() {
        return Err(invalid(path, "empty path"));
    }
    if is_shell_script(path) {
        return Err(invalid(path, "batch scripts are disallowed"));
    }
    let canonical = fs::canonicalize(path)
        .await
        .map_err(|err| match err.kind() {
            io::ErrorKind::NotFound => invalid(path, "path does not exist"),
            _ => MediaError::io("canonicalize binary", path, err),
        })?;
    if is_shell_script(&canonical) {
        return Err(invalid(&canonical, "batch scripts are disallowed"));
    }
    if cfg!(windows) && !has_extension(&canonical, "exe") {
        return Err(invalid(
            &canonical,
            "a Windows executable must have the .exe extension",
        ));
    }
    if validate_local_path(&canonical).is_err() {
        return Err(invalid(&canonical, "expected a safe local executable path"));
    }
    let metadata = fs::metadata(&canonical)
        .await
        .map_err(|err| MediaError::io("inspect binary", &canonical, err))?;
    if !metadata.is_file() {
        return Err(invalid(&canonical, "expected a regular file"));
    }
    Ok(canonical)
}

fn is_shell_script(path: &Path) -> bool {
    has_extension(path, "bat") || has_extension(path, "cmd")
}

pub(crate) fn has_extension(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

fn validate_checksum(tool: &'static str, expected: &str) -> Result<(), MediaError> {
    if expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(MediaError::InvalidChecksum { tool })
    }
}

pub(crate) async fn verify_sha256(
    tool: &'static str,
    path: &Path,
    expected: Option<&str>,
) -> Result<String, MediaError> {
    let Some(expected) = expected else {
        return Ok(String::new());
    };
    let mut file = fs::File::open(path)
        .await
        .map_err(|err| MediaError::io("open binary", path, err))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let size = file
            .read(&mut buffer)
            .await
            .map_err(|err| MediaError::io("hash binary", path, err))?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    let actual = hex::encode(hash.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(MediaError::ChecksumMismatch {
            tool,
            path: path.to_owned(),
            expected: expected.into(),
            actual,
        });
    }
    Ok(actual)
}

pub(crate) fn command(path: &Path, tool: &str) -> Command {
    let mut cmd = Command::new(path);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_remove("FFREPORT")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    if tool == YTDLP.name {
        cmd.env("YTDLP_NO_PLUGINS", "1");
    }
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

pub(crate) struct SidecarChild {
    #[cfg(windows)]
    job: Option<std::os::windows::io::OwnedHandle>,
    pub(crate) child: Child,
}

impl SidecarChild {
    pub(crate) async fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait().await;
        // Descendants can inherit the pipes and keep the output readers alive.
        #[cfg(windows)]
        drop(self.job.take());
        status
    }
}

pub(crate) fn spawn_sidecar(cmd: &mut Command) -> io::Result<SidecarChild> {
    #[cfg(windows)]
    let job = {
        cmd.creation_flags(0x0800_0000 | windows_job::CREATE_SUSPENDED); // CREATE_NO_WINDOW
        windows_job::create()?
    };
    let child = cmd.spawn()?;
    #[cfg(windows)]
    let job = Some(windows_job::assign_and_resume(job, &child)?);
    Ok(SidecarChild {
        #[cfg(windows)]
        job,
        child,
    })
}

pub(crate) async fn capture(
    mut cmd: Command,
    path: &Path,
    tool: &'static str,
    timeout: Duration,
    stdout_limit: usize,
) -> Result<Vec<u8>, MediaError> {
    tokio::time::timeout(timeout, async {
        let mut child = spawn_sidecar(&mut cmd)?;
        let stdout = child.child.stdout.take().expect("stdout is piped");
        let stderr = child.child.stderr.take().expect("stderr is piped");
        let (output, stderr, status) = tokio::try_join!(
            async move {
                let mut output = Vec::new();
                stdout
                    .take(stdout_limit as u64 + 1)
                    .read_to_end(&mut output)
                    .await?;
                if output.len() > stdout_limit {
                    return Err(io::Error::new(
                        io::ErrorKind::FileTooLarge,
                        "sidecar stdout limit exceeded",
                    ));
                }
                Ok(output)
            },
            read_stderr(stderr),
            child.wait()
        )?;
        Ok::<_, io::Error>((output, stderr, status))
    })
    .await
    .map_err(|_| MediaError::Timeout { tool, timeout })?
    .map_err(|err| {
        if err.kind() == io::ErrorKind::FileTooLarge {
            MediaError::InvalidToolOutput {
                tool,
                kind: "stdout",
            }
        } else {
            MediaError::io("run sidecar", path, err)
        }
    })
    .and_then(|(output, stderr, status)| {
        if !status.success() {
            return Err(MediaError::ToolFailed {
                tool,
                status,
                stderr,
            });
        }
        Ok(output)
    })
}

pub(crate) async fn read_stderr(mut pipe: impl AsyncRead + Unpin) -> io::Result<String> {
    const LIMIT: usize = 8192;
    let mut tail = Vec::new();
    let mut buffer = [0_u8; LIMIT];
    loop {
        let count = pipe.read(&mut buffer).await?;
        if count == 0 {
            return Ok(String::from_utf8_lossy(&tail).trim().to_owned());
        }
        let overflow = (tail.len() + count).saturating_sub(LIMIT);
        tail.drain(..overflow);
        tail.extend_from_slice(&buffer[..count]);
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let dir = env::temp_dir().join(format!("slipstream-toolchain-{}", Uuid::new_v4()));
            std::fs::create_dir(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn unpinned_discovery_does_not_open_the_binary_for_hashing() {
        let dir = TempDir::new();
        let missing = dir.0.join("missing.exe");
        assert_eq!(verify_sha256("yt-dlp", &missing, None).await.unwrap(), "");
    }

    #[tokio::test]
    async fn sha256_pins_are_checked_before_execution() {
        let dir = TempDir::new();
        let path = dir.0.join("ffmpeg.exe");
        fs::write(&path, b"abc").await.unwrap();
        let known = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(
            verify_sha256("ffmpeg", &path, Some(&known.to_ascii_uppercase()))
                .await
                .unwrap(),
            known
        );
        let mut config = ToolchainConfig {
            ffmpeg_path: Some(path),
            expected_ffmpeg_sha256: Some("0".repeat(64)),
            ..ToolchainConfig::default()
        };
        assert!(
            matches!(MediaToolchain::discover_ffmpeg_only(config.clone()).await,
            Err(MediaError::ChecksumMismatch { tool: "ffmpeg", actual, .. }) if actual == known)
        );
        config.expected_ffmpeg_sha256 = Some("g".repeat(64));
        assert!(matches!(
            MediaToolchain::discover_ffmpeg_only(config).await,
            Err(MediaError::InvalidChecksum { tool: "ffmpeg" })
        ));
    }

    #[tokio::test]
    async fn rejects_non_binaries_and_batch_files() {
        let dir = TempDir::new();
        let directory = dir.0.join("directory.exe");
        fs::create_dir(&directory).await.unwrap();
        let missing = dir.0.join("missing.exe");
        let batch = dir.0.join("script.CmD");
        fs::write(&batch, "").await.unwrap();
        for path in [Path::new(""), &directory, &missing, &batch] {
            assert!(matches!(
                canonical_binary("ffmpeg", path).await,
                Err(MediaError::InvalidBinary { .. })
            ));
        }
    }

    #[test]
    fn custom_ytdlp_version_guard_refuses_ancient_releases() {
        assert_eq!(parse_ytdlp_calver("2023.12.30"), Some((2023, 12, 30)));
        assert_eq!(parse_ytdlp_calver("v2024.01.01"), Some((2024, 1, 1)));
        assert_eq!(parse_ytdlp_calver("2025.03.21.232705"), Some((2025, 3, 21)));

        let err = validate_custom_ytdlp_version("2023.11.16").unwrap_err();
        assert!(matches!(err, MediaError::RuntimeDiagnostic(_)));
        assert!(err.to_string().contains("2024.01.01"));

        let err_old = validate_custom_ytdlp_version("2022.05.18").unwrap_err();
        assert!(matches!(err_old, MediaError::RuntimeDiagnostic(_)));

        assert!(validate_custom_ytdlp_version("2024.01.01").is_ok());
        assert!(validate_custom_ytdlp_version("2026.02.04").is_ok());
    }
}
