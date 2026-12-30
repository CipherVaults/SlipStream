use std::{io, path::PathBuf, process::ExitStatus, time::Duration};

use slipstream_protocol::{PathSecurityError, UrlSecurityError};
use thiserror::Error;

/// User-facing refusal shown when media is protected by DRM.
pub const DRM_PROTECTED_MESSAGE: &str = "This media is DRM-protected and cannot be downloaded.";

#[derive(Debug, Error)]
pub enum MediaError {
    #[error(transparent)]
    Url(#[from] UrlSecurityError),
    #[error(transparent)]
    Path(#[from] PathSecurityError),
    #[error("invalid {kind}: {value:?}")]
    InvalidArgument { kind: &'static str, value: String },
    #[error("{tool} was not found on PATH")]
    BinaryNotFound { tool: &'static str },
    #[error("invalid {tool} binary at {path:?}: {reason}")]
    InvalidBinary {
        tool: &'static str,
        path: PathBuf,
        reason: &'static str,
    },
    #[error("the pinned SHA-256 for {tool} must contain exactly 64 hexadecimal digits")]
    InvalidChecksum { tool: &'static str },
    #[error("SHA-256 mismatch for {tool} at {path:?}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        tool: &'static str,
        path: PathBuf,
        expected: String,
        actual: String,
    },
    #[error("{tool} is required for this operation")]
    MissingTool { tool: &'static str },
    #[error("{0}")]
    RuntimeDiagnostic(String),
    #[error("{0}")]
    DrmProtected(String),
    #[error("media stream URL expired (HTTP 403 or 410)")]
    ExpiredStream,
    #[error("media HTTP transfer failed: {0}")]
    Stream(String),
    #[error("could not update {tool}: {reason}")]
    HelperUpdate { tool: &'static str, reason: String },
    #[error("{tool} timed out after {timeout:?}")]
    Timeout {
        tool: &'static str,
        timeout: Duration,
    },
    #[error("{tool} failed with {status}: {stderr}")]
    ToolFailed {
        tool: &'static str,
        status: ExitStatus,
        stderr: String,
    },
    #[error("{tool} returned an invalid or oversized {kind}")]
    InvalidToolOutput {
        tool: &'static str,
        kind: &'static str,
    },
    #[error("The site returned more media metadata than SlipStream can read. Try a single video link or a smaller playlist.")]
    ProbeMetadataTooLarge,
    #[error("{action} {path:?}: {source}")]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid yt-dlp probe JSON: {0}")]
    ProbeJson(#[from] serde_json::Error),
    #[error("no media files were produced")]
    NoMedia,
    #[error("destination already exists: {0:?}")]
    DestinationExists(PathBuf),
    #[error("publishing failed after committing {published:?}: {source}")]
    PartialPublish {
        published: Vec<PathBuf>,
        #[source]
        source: Box<MediaError>,
    },
}

/// Returns `true` when `yt-dlp` stderr indicates that the requested media is
/// DRM-protected.
pub fn is_drm_stderr(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    [
        "[drm]",
        "drm protected",
        "drm-protected",
        "known to use drm",
        "protected by drm",
        "drm protection",
    ]
    .iter()
    .any(|marker| lower.contains(marker))
}

impl MediaError {
    pub(crate) fn drm_protected(reason: &str) -> Self {
        tracing::debug!(reason, "rejected DRM-protected media");
        Self::DrmProtected(DRM_PROTECTED_MESSAGE.to_owned())
    }

    pub(crate) fn tool_failed(tool: &'static str, status: ExitStatus, mut stderr: String) -> Self {
        if tool == "yt-dlp" && is_drm_stderr(&stderr) {
            return Self::drm_protected(&stderr);
        }
        if tool == "yt-dlp" && stderr.contains("Postprocessing:") {
            stderr.push_str(
                "\nFFmpeg could not finish processing the downloaded streams. Try another quality or format, and check FFmpeg and FFprobe in Settings.",
            );
        }
        Self::ToolFailed {
            tool,
            status,
            stderr,
        }
    }

    pub(crate) fn argument(kind: &'static str, value: impl Into<String>) -> Self {
        Self::InvalidArgument {
            kind,
            value: value.into(),
        }
    }

    pub(crate) fn io(action: &'static str, path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            action,
            path: path.into(),
            source,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    fn failure_status() -> ExitStatus {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(1)
    }

    #[cfg(unix)]
    fn failure_status() -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(1 << 8)
    }

    #[test]
    fn detects_ytdlp_drm_stderr_and_maps_to_drm_protected() {
        for stderr in [
            "ERROR: [generic] dash: This video is DRM protected",
            "ERROR: [DRM] This content cannot be downloaded",
            "ERROR: This site is known to use DRM protection",
            "ERROR: stream is DRM-protected",
            "ERROR: video is protected by DRM",
        ] {
            assert!(is_drm_stderr(stderr), "expected DRM match for: {stderr}");
            let err = MediaError::tool_failed("yt-dlp", failure_status(), stderr.to_owned());
            assert!(
                matches!(err, MediaError::DrmProtected(ref msg) if msg == DRM_PROTECTED_MESSAGE)
            );
            assert_eq!(err.to_string(), DRM_PROTECTED_MESSAGE);
        }

        for non_drm in [
            "ERROR: HTTP Error 403: Forbidden",
            "ERROR: Unable to download https://example.com/bdrm-clip.mp4",
            "ERROR: Sign in to confirm you're not a bot",
        ] {
            assert!(
                !is_drm_stderr(non_drm),
                "unexpected DRM match for: {non_drm}"
            );
            let err = MediaError::tool_failed("yt-dlp", failure_status(), non_drm.to_owned());
            assert!(matches!(err, MediaError::ToolFailed { .. }));
        }
    }
}
