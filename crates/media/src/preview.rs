//! Preview-while-downloading readiness inspection for staged media files.

use std::{
    fs::{self, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{args::validate_local_path, motw::is_regular_file};

/// Default minimum initial bytes required before signaling preview readiness (512 KiB).
pub const DEFAULT_PREVIEW_MIN_BYTES: u64 = 512 * 1024;

/// Preview readiness state for an active media download's staging file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreviewReadiness {
    /// Staging file exists, is readable, and has at least `min_bytes` written.
    Ready { path: PathBuf, available_bytes: u64 },
    /// Staging file is still accumulating initial playable header bytes.
    Buffering {
        available_bytes: u64,
        required_bytes: u64,
    },
    /// Preview is not available for this path (invalid path, non-regular file, or unreadable).
    Unavailable { reason: String },
}

impl PreviewReadiness {
    /// Returns `true` when the staging file can be opened read-only in a media player.
    pub fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Checks whether `stage_path` is safely readable and has at least `min_bytes`
/// written so the desktop can launch it read-only in the user's media player.
pub fn check_preview_ready(stage_path: &Path, min_bytes: u64) -> PreviewReadiness {
    let required_bytes = min_bytes.max(1);
    if validate_local_path(stage_path).is_err() {
        return PreviewReadiness::Unavailable {
            reason: "invalid staging path".into(),
        };
    }

    let metadata = match fs::symlink_metadata(stage_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return PreviewReadiness::Buffering {
                available_bytes: 0,
                required_bytes,
            };
        }
        Err(err) => {
            return PreviewReadiness::Unavailable {
                reason: format!("could not inspect staging file: {err}"),
            };
        }
    };

    if !is_regular_file(&metadata) {
        return PreviewReadiness::Unavailable {
            reason: "staging path is not a regular file".into(),
        };
    }

    if let Err(err) = OpenOptions::new().read(true).open(stage_path) {
        return PreviewReadiness::Unavailable {
            reason: format!("staging file is not readable: {err}"),
        };
    }

    let available_bytes = metadata.len();
    if available_bytes >= required_bytes {
        PreviewReadiness::Ready {
            path: stage_path.to_path_buf(),
            available_bytes,
        }
    } else {
        PreviewReadiness::Buffering {
            available_bytes,
            required_bytes,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("slipstream-preview-test-{}-{name}", Uuid::new_v4()))
    }

    #[test]
    fn reports_buffering_then_ready_as_bytes_grow() {
        let path = temp_path("clip.mp4");
        assert_eq!(
            check_preview_ready(&path, 1024),
            PreviewReadiness::Buffering {
                available_bytes: 0,
                required_bytes: 1024,
            }
        );

        fs::write(&path, vec![0xAA; 512]).unwrap();
        let buffering = check_preview_ready(&path, 1024);
        assert!(!buffering.is_ready());
        assert_eq!(
            buffering,
            PreviewReadiness::Buffering {
                available_bytes: 512,
                required_bytes: 1024,
            }
        );

        fs::write(&path, vec![0xAA; 2048]).unwrap();
        let ready = check_preview_ready(&path, 1024);
        assert!(ready.is_ready());
        assert_eq!(
            ready,
            PreviewReadiness::Ready {
                path: path.clone(),
                available_bytes: 2048,
            }
        );

        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn rejects_directories_and_invalid_paths() {
        let dir = temp_path("dir");
        fs::create_dir(&dir).unwrap();
        assert!(matches!(
            check_preview_ready(&dir, 64),
            PreviewReadiness::Unavailable { .. }
        ));
        fs::remove_dir(&dir).unwrap();

        let traversal = PathBuf::from("../escape.mp4");
        assert!(matches!(
            check_preview_ready(&traversal, 64),
            PreviewReadiness::Unavailable { .. }
        ));
    }
}
