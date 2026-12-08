use std::{fs, io, path::Path};

use slipstream_protocol::validate_http_url;

use crate::{args::validate_local_path, MediaError};

/// Writes the Internet zone marker on Windows. The URL is validated on all platforms.
pub fn write_mark_of_the_web(path: &Path, source_url: &str) -> Result<(), MediaError> {
    validate_local_path(path)?;
    let url = sanitize_motw_url(source_url)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|err| MediaError::io("inspect media for Mark-of-the-Web", path, err))?;
    if !is_regular_file(&metadata) {
        return Err(MediaError::argument(
            "Mark-of-the-Web file",
            path.to_string_lossy(),
        ));
    }

    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        if let Err(err) = fs::write(
            std::path::PathBuf::from(stream),
            format!("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={url}\r\n"),
        ) {
            // FAT32 and exFAT reject alternate data stream names.
            if !matches!(err.raw_os_error(), Some(1 | 50 | 123)) {
                return Err(MediaError::io("write Mark-of-the-Web", path, err));
            }
        }
    }
    #[cfg(not(windows))]
    let _ = url;

    Ok(())
}

/// Publishes a file from an owned staging directory on the destination volume.
/// The destination must have been validated by the caller.
pub fn publish_staged_file(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        }

        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let source = wide(source);
        let target = wide(destination);
        // Write through without replacing an existing destination or copying across volumes.
        if unsafe { MoveFileExW(source.as_ptr(), target.as_ptr(), 0x8) } != 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::PermissionDenied
            && fs::symlink_metadata(destination).is_ok()
        {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        Err(error)
    }
    #[cfg(not(windows))]
    fs::hard_link(source, destination)
}

pub(crate) async fn publish_staged_file_async(source: &Path, destination: &Path) -> io::Result<()> {
    let source = source.to_owned();
    let destination = destination.to_owned();
    tokio::task::spawn_blocking(move || publish_staged_file(&source, &destination))
        .await
        .map_err(io::Error::other)?
}

fn sanitize_motw_url(source_url: &str) -> Result<String, MediaError> {
    let mut url = validate_http_url(source_url)?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    Ok(url.into())
}

pub(crate) fn is_regular_file(metadata: &fs::Metadata) -> bool {
    metadata.is_file() && !is_reparse_point(metadata)
}

pub(crate) fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_credentials_from_motw_host_url() {
        assert_eq!(
            sanitize_motw_url("https://alice:secret@example.com/media/clip.mp4?token=1").unwrap(),
            "https://example.com/media/clip.mp4?token=1"
        );
        assert_eq!(
            sanitize_motw_url("http://user@cdn.example.org/video.webm").unwrap(),
            "http://cdn.example.org/video.webm"
        );
    }
}
