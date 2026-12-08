use std::{io, path::PathBuf, process::ExitStatus, time::Duration};

use slipstream_protocol::{PathSecurityError, UrlSecurityError};
use thiserror::Error;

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

impl MediaError {
    pub(crate) fn tool_failed(tool: &'static str, status: ExitStatus, mut stderr: String) -> Self {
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
