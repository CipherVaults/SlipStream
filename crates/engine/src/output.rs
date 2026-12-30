use crate::storage::{DurableBoundary, Record};
use crate::{EngineError, Result};
use md5::Md5;
use sha2::{Digest, Sha256};
use slipstream_protocol::security::MAX_FILENAME_BYTES;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
#[cfg(windows)]
use std::io::Write;
use std::path::Path;

pub(crate) fn regular_file_length(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !is_reparse_point(&meta) => Ok(Some(meta.len())),
        Ok(_) => Err(EngineError::InvalidState(
            "expected a regular download file",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
pub(crate) fn available_disk_space(path: &Path) -> std::io::Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let path: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    // The UTF-16 directory is NUL terminated and available is an initialized out parameter.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            path.as_ptr(),
            &mut available,
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

#[cfg(unix)]
pub(crate) fn available_disk_space(path: &Path) -> std::io::Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut stats = MaybeUninit::uninit();
    // statvfs initializes the output on success.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let stats = unsafe { stats.assume_init() };
    Ok((u128::from(stats.f_bavail) * u128::from(stats.f_frsize)).min(u128::from(u64::MAX)) as u64)
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn available_disk_space(_path: &Path) -> std::io::Result<u64> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskReservation {
    pub volume_key: String,
    pub remaining_bytes: u64,
}

/// Return a normalized storage volume / mount root key for `path` so downloads
/// targeting the same underlying filesystem share a disk-space reservation pool.
pub fn storage_volume_key(path: &Path) -> String {
    #[cfg(windows)]
    {
        if let Some(volume) = windows_volume_path_name(path) {
            return normalize_windows_volume_key(&volume);
        }
        windows_prefix_volume_key(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for ancestor in path.ancestors() {
            if let Ok(meta) = fs::metadata(ancestor) {
                return format!("dev:{}", meta.dev());
            }
        }
        "/".to_owned()
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        "default".to_owned()
    }
}

#[cfg(windows)]
fn windows_volume_path_name(path: &Path) -> Option<String> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;

    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            continue;
        }
        let wide: Vec<u16> = ancestor
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut buffer = vec![0_u16; wide.len().max(260) + 16];
        // Both buffers are valid for the duration of the call; buffer length is passed in UTF-16 code units.
        let ok =
            unsafe { GetVolumePathNameW(wide.as_ptr(), buffer.as_mut_ptr(), buffer.len() as u32) };
        if ok != 0 {
            let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
            if len > 0 {
                return Some(
                    std::ffi::OsString::from_wide(&buffer[..len])
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    None
}

#[cfg(windows)]
fn normalize_windows_volume_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = if let Some(unc) = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{unc}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    };
    let mut normalized = stripped.replace('/', r"\").to_ascii_lowercase();
    if !normalized.ends_with('\\') {
        normalized.push('\\');
    }
    normalized
}

#[cfg(windows)]
fn windows_prefix_volume_key(path: &Path) -> String {
    use std::path::{Component, Prefix};
    if let Some(Component::Prefix(prefix)) = path.components().next() {
        let key = match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                format!("{}:\\", (drive as char).to_ascii_lowercase())
            }
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                format!(
                    "\\\\{}\\{}\\",
                    server.to_string_lossy().to_ascii_lowercase(),
                    share.to_string_lossy().to_ascii_lowercase()
                )
            }
            Prefix::DeviceNS(device) => {
                format!("\\\\.\\{}\\", device.to_string_lossy().to_ascii_lowercase())
            }
            Prefix::Verbatim(raw) => normalize_windows_volume_key(&raw.to_string_lossy()),
        };
        return key;
    }
    normalize_windows_volume_key(&path.to_string_lossy())
}

/// Compute effective free space on `target_volume_key` after subtracting
/// `remaining_bytes` reserved by other active/queued downloads on the same volume.
///
/// Returns `(available_after_reservations, reserved_on_volume)`.
pub fn available_space_after_reservations<'a>(
    volume_free_bytes: u64,
    target_volume_key: &str,
    other_reservations: impl IntoIterator<Item = &'a DiskReservation>,
) -> (u64, u64) {
    let reserved = other_reservations
        .into_iter()
        .filter(|entry| entry.volume_key.eq_ignore_ascii_case(target_volume_key))
        .fold(0_u64, |acc, entry| {
            acc.saturating_add(entry.remaining_bytes)
        });
    (volume_free_bytes.saturating_sub(reserved), reserved)
}

/// Validate that `needed_bytes` fits into the remaining free space on `target_volume_key`
/// after subtracting all other active/queued reservations targeting the same volume.
pub fn check_disk_space_with_reservations<'a>(
    volume_free_bytes: u64,
    target_volume_key: &str,
    needed_bytes: u64,
    other_reservations: impl IntoIterator<Item = &'a DiskReservation>,
) -> Result<()> {
    let (available_bytes, reserved_bytes) = available_space_after_reservations(
        volume_free_bytes,
        target_volume_key,
        other_reservations,
    );
    if needed_bytes > available_bytes {
        return Err(EngineError::InsufficientDiskSpace {
            needed_bytes,
            available_bytes,
            reserved_bytes,
        });
    }
    Ok(())
}

/// Compute additional disk bytes required for a transfer whose target size is
/// `total` and durable/reported downloaded progress is `downloaded`.
///
/// On Windows (`preallocated_on_disk == true`), `set_len(total)` allocates a
/// non-sparse `.slipstream-part` file immediately and deducts `part_len` from
/// OS free space, so only the unallocated delta `total - part_len` still needs
/// additional disk space.
pub(crate) fn additional_bytes_needed(
    total: u64,
    downloaded: u64,
    part_len: Option<u64>,
    preallocated_on_disk: bool,
) -> u64 {
    let remaining = total.saturating_sub(downloaded);
    if preallocated_on_disk {
        match part_len {
            Some(allocated) => total.saturating_sub(allocated),
            None => remaining,
        }
    } else {
        remaining
    }
}

#[cfg(windows)]
pub(crate) fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    meta.file_attributes() & 0x400 != 0
}

#[cfg(not(windows))]
pub(crate) fn is_reparse_point(meta: &fs::Metadata) -> bool {
    meta.file_type().is_symlink()
}

pub(crate) fn reset_part(path: &Path, total: Option<u64>) -> Result<()> {
    let file = if regular_file_length(path)?.is_some() {
        OpenOptions::new().write(true).truncate(true).open(path)?
    } else {
        OpenOptions::new().write(true).create_new(true).open(path)?
    };
    file.set_len(total.unwrap_or(0))?;
    file.sync_all()?;
    Ok(())
}

pub(crate) const BOUNDARY_BYTES: u64 = 4096;

pub(crate) async fn checkpoint_boundary(
    file: &mut tokio::fs::File,
    start: u64,
    cursor: u64,
) -> Result<DurableBoundary> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let size = (cursor - start).min(BOUNDARY_BYTES) as usize;
    let mut buffer = [0; BOUNDARY_BYTES as usize];
    let bytes = &mut buffer[..size];
    file.seek(std::io::SeekFrom::Start(start)).await?;
    file.read_exact(bytes).await?;
    let first = Sha256::digest(&*bytes).into();
    file.seek(std::io::SeekFrom::Start(cursor - size as u64))
        .await?;
    file.read_exact(bytes).await?;
    let last = Sha256::digest(bytes).into();
    Ok(DurableBoundary {
        cursor,
        first,
        last,
    })
}

pub(crate) struct Verification {
    pub digest: String,
    pub sha256_verified: Option<bool>,
    pub mismatch: Option<&'static str>,
}

fn file_hashes(
    path: &Path,
    want_md5: bool,
    check: impl Fn() -> Result<()>,
) -> Result<(String, Option<String>)> {
    let mut file = File::open(path)?;
    let mut sha = Sha256::new();
    let mut md5 = want_md5.then(Md5::new);
    let mut buffer = vec![0; 256 * 1024];
    loop {
        check()?;
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        sha.update(&buffer[..len]);
        if let Some(md5) = &mut md5 {
            md5.update(&buffer[..len]);
        }
    }
    Ok((
        hex::encode(sha.finalize()),
        md5.map(|md5| hex::encode(md5.finalize())),
    ))
}

pub(crate) fn prepare_commit(
    record: &Record,
    mark: bool,
    check: impl Fn() -> Result<()>,
) -> Result<Verification> {
    let (part, _) = record.paths()?;
    if regular_file_length(&part)? != record.total || record.total.is_none() {
        return Err(EngineError::InvalidState(
            "part file length differs from download size",
        ));
    }
    OpenOptions::new().write(true).open(&part)?.sync_all()?;
    let (digest, md5) = file_hashes(&part, record.expected_md5.is_some(), &check)?;
    let sha256_verified = record
        .expected_sha256
        .as_ref()
        .map(|expected| *expected == digest);
    let mismatch = if sha256_verified == Some(false) {
        Some("SHA-256")
    } else if record.expected_md5 != md5 {
        Some("MD5")
    } else {
        None
    };
    if mismatch.is_none() {
        check()?;
        if mark {
            let source = crate::storage::redact_request_url(&record.source_url);
            let referrer = record
                .referrer
                .as_deref()
                .filter(|_| !record.private_window)
                .map(crate::storage::redact_request_url);
            mark_of_the_web(&part, &source, referrer.as_deref())?;
        }
    }
    Ok(Verification {
        digest,
        sha256_verified,
        mismatch,
    })
}

pub(crate) fn recovered_commit(record: &Record) -> Result<bool> {
    let Some(digest) = &record.commit_digest else {
        return Ok(false);
    };
    let (part, final_path) = record.paths()?;
    let Some(total) = record.total else {
        return Ok(false);
    };
    match regular_file_length(&final_path) {
        Ok(Some(length)) if length == total => {}
        Ok(_) | Err(EngineError::InvalidState(_)) => return Ok(false),
        Err(error) => return Err(error),
    }
    let part_exists = regular_file_length(&part)?.is_some();
    if part_exists && !same_file(&part, &final_path)? {
        return Ok(false);
    }
    if file_hashes(&final_path, false, || Ok(()))?.0 != *digest {
        return Ok(false);
    }
    if part_exists {
        fs::remove_file(part)?;
    }
    Ok(true)
}

#[cfg(unix)]
fn same_file(part: &Path, final_path: &Path) -> std::io::Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let part = fs::metadata(part)?;
    let final_path = fs::metadata(final_path)?;
    Ok(part.dev() == final_path.dev() && part.ino() == final_path.ino())
}

#[cfg(not(unix))]
fn same_file(_part: &Path, _final_path: &Path) -> std::io::Result<bool> {
    Ok(false)
}

pub(crate) async fn commit(record: &Record) -> Result<()> {
    let (part, final_path) = record.paths()?;
    let overwrite = record.overwrite_existing;
    let directory = record.save_dir.clone();
    tokio::task::spawn_blocking(move || {
        #[cfg(windows)]
        let _directory_handle = overwrite
            .then(|| hold_commit_directory(&directory))
            .transpose()?;
        if overwrite {
            if final_path.parent() != Some(directory.as_path())
                || fs::canonicalize(&directory)? != directory
            {
                return Err(EngineError::InvalidState("download directory changed"));
            }
            for ancestor in directory.ancestors().filter(|path| path.is_absolute()) {
                let metadata = fs::symlink_metadata(ancestor)?;
                if !metadata.is_dir() || is_reparse_point(&metadata) {
                    return Err(EngineError::InvalidState("unsafe download directory"));
                }
            }
            if regular_file_length(&part)?.is_none() {
                return Err(EngineError::InvalidState("missing download part file"));
            }
        }
        move_file(&part, &final_path, overwrite)
    })
    .await?
}

#[cfg(windows)]
fn hold_commit_directory(directory: &Path) -> Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x80;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    // Keep the destination directory open without write or delete sharing until the move.
    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(directory)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(EngineError::InvalidState("unsafe download directory"));
    }
    Ok(file)
}

pub fn numbered_filename(filename: &str, number: usize) -> String {
    if number == 0 {
        return filename.to_owned();
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(filename);
    let suffix = format!(" ({number})");
    if let Some(extension) = path.extension().and_then(|extension| extension.to_str()) {
        let available = MAX_FILENAME_BYTES - suffix.len() - 1;
        let first_char = stem.chars().next().map_or(0, char::len_utf8);
        let extension = &extension[..extension.floor_char_boundary(available - first_char)];
        let extension = extension.trim_end_matches(['.', ' ']);
        if !extension.is_empty() {
            let stem = &stem[..stem.floor_char_boundary(available - extension.len())];
            return format!("{stem}{suffix}.{extension}");
        }
    }
    let stem = &stem[..stem.floor_char_boundary(MAX_FILENAME_BYTES - suffix.len())];
    format!("{stem}{suffix}")
}

#[cfg(windows)]
pub(crate) fn move_file(part: &Path, final_path: &Path, overwrite: bool) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const ERROR_SHARING_VIOLATION: i32 = 32;

    let wide = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let part = wide(part);
    let destination = wide(final_path);
    let flags = if overwrite {
        MOVEFILE_WRITE_THROUGH | MOVEFILE_REPLACE_EXISTING
    } else {
        MOVEFILE_WRITE_THROUGH
    };
    // Both owned, NUL-terminated strings live across the call. The source and
    // destination share a directory and the flags forbid copy.
    for attempt in 0..5 {
        if overwrite {
            regular_file_length(final_path)?;
        }
        if unsafe { MoveFileExW(part.as_ptr(), destination.as_ptr(), flags) } != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) && attempt < 4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        if !overwrite
            && error.kind() == std::io::ErrorKind::PermissionDenied
            && fs::symlink_metadata(final_path).is_ok()
        {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists).into());
        }
        return Err(error.into());
    }
    unreachable!("move_file loop always returns on final attempt")
}

#[cfg(not(windows))]
pub(crate) fn move_file(part: &Path, final_path: &Path, overwrite: bool) -> Result<()> {
    if overwrite {
        regular_file_length(final_path)?;
        fs::rename(part, final_path)?;
    } else {
        fs::hard_link(part, final_path)?;
        fs::remove_file(part)?;
    }
    File::open(final_path.parent().unwrap_or_else(|| Path::new(".")))?.sync_all()?;
    Ok(())
}

#[cfg(any(windows, test))]
fn is_unsupported_ads_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Unsupported
        || matches!(error.raw_os_error(), Some(1 | 50 | 87 | 123))
}

#[cfg(windows)]
pub(crate) fn mark_of_the_web(path: &Path, host: &str, referrer: Option<&str>) -> Result<()> {
    let mut stream = path.as_os_str().to_os_string();
    stream.push(":Zone.Identifier");
    let mut file = match File::create(stream) {
        Ok(file) => file,
        Err(error) if is_unsupported_ads_error(&error) => {
            tracing::debug!(
                path = %path.display(),
                %error,
                "skipping Zone.Identifier on filesystem without ADS support"
            );
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let clean = |url: &str| {
        crate::http::sanitize_http_url_credentials(url)
            .unwrap_or_else(|| url.replace(['\r', '\n', '\0'], ""))
    };
    let write_res: std::io::Result<()> = (|| {
        write!(file, "[ZoneTransfer]\r\nZoneId=3\r\n")?;
        if let Some(referrer) = referrer.and_then(crate::http::sanitize_http_url_credentials) {
            write!(file, "ReferrerUrl={referrer}\r\n")?;
        }
        write!(file, "HostUrl={}\r\n", clean(host))?;
        file.sync_all()?;
        Ok(())
    })();
    match write_res {
        Ok(()) => Ok(()),
        Err(error) if is_unsupported_ads_error(&error) => {
            tracing::debug!(
                path = %path.display(),
                %error,
                "skipping Zone.Identifier write on filesystem without ADS support"
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(windows))]
pub(crate) fn mark_of_the_web(_path: &Path, _host: &str, _referrer: Option<&str>) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod reservation_tests {
    use super::*;

    #[test]
    fn available_space_subtracts_same_volume_and_ignores_other_volumes() {
        let reservations = vec![
            DiskReservation {
                volume_key: "c:\\".into(),
                remaining_bytes: 300,
            },
            DiskReservation {
                volume_key: "C:\\".into(),
                remaining_bytes: 250,
            },
            DiskReservation {
                volume_key: "d:\\".into(),
                remaining_bytes: 9_000,
            },
            DiskReservation {
                volume_key: "\\\\nas\\media\\".into(),
                remaining_bytes: 5_000,
            },
        ];

        // Same volume ("c:\") subtracts 300 + 250 = 550; other volumes are excluded.
        assert_eq!(
            available_space_after_reservations(1_000, "c:\\", &reservations),
            (450, 550)
        );
        // Exact fit succeeds.
        assert!(check_disk_space_with_reservations(1_000, "c:\\", 450, &reservations).is_ok());
        // Over-commit fails fast with detailed insufficient-space error.
        let err = check_disk_space_with_reservations(1_000, "c:\\", 451, &reservations)
            .expect_err("over-committed disk space must fail");
        assert!(matches!(
            err,
            EngineError::InsufficientDiskSpace {
                needed_bytes: 451,
                available_bytes: 450,
                reserved_bytes: 550,
            }
        ));
        let msg = err.to_string();
        assert!(msg.contains("451") && msg.contains("450") && msg.contains("550"));

        // Different volume ("e:\") has zero reservations.
        assert_eq!(
            available_space_after_reservations(1_000, "e:\\", &reservations),
            (1_000, 0)
        );
        // Over-reserved volume saturates cleanly at 0 without underflow.
        assert_eq!(
            available_space_after_reservations(500, "d:\\", &reservations),
            (0, 9_000)
        );
    }

    #[test]
    fn storage_volume_key_matches_paths_on_same_volume() {
        let root = std::env::temp_dir();
        let a = root.join("slipstream-vol-a");
        let b = root.join("slipstream-vol-b");
        assert_eq!(storage_volume_key(&a), storage_volume_key(&b));
        #[cfg(windows)]
        {
            assert_eq!(
                windows_prefix_volume_key(Path::new(r"C:\Downloads\a.bin")),
                "c:\\"
            );
            assert_eq!(
                windows_prefix_volume_key(Path::new(r"\\?\D:\Media\b.bin")),
                "d:\\"
            );
            assert_ne!(
                windows_prefix_volume_key(Path::new(r"C:\Downloads")),
                windows_prefix_volume_key(Path::new(r"D:\Downloads"))
            );
        }
    }

    #[test]
    fn additional_bytes_needed_accounts_for_windows_preallocated_parts() {
        // Windows non-sparse preallocation: full part already subtracted from OS free space.
        assert_eq!(
            additional_bytes_needed(10_000, 1_000, Some(10_000), true),
            0
        );
        // Partially grown part only needs the unallocated delta.
        assert_eq!(
            additional_bytes_needed(10_000, 1_000, Some(4_000), true),
            6_000
        );
        // Oversized part saturates safely at 0.
        assert_eq!(
            additional_bytes_needed(10_000, 1_000, Some(12_000), true),
            0
        );
        // Unallocated queued/paused transfer without part file still needs total - downloaded.
        assert_eq!(additional_bytes_needed(10_000, 0, None, true), 10_000);
        assert_eq!(additional_bytes_needed(10_000, 2_500, None, true), 7_500);

        // Non-Windows sparse files still need total - downloaded even when logical len == total.
        assert_eq!(
            additional_bytes_needed(10_000, 1_000, Some(10_000), false),
            9_000
        );
    }

    #[test]
    fn motw_unsupported_ads_errors_match_only_unsupported_filesystems() {
        assert!(is_unsupported_ads_error(&std::io::Error::from(
            std::io::ErrorKind::Unsupported
        )));
        for code in [1, 50, 87, 123] {
            assert!(is_unsupported_ads_error(
                &std::io::Error::from_raw_os_error(code)
            ));
        }
        assert!(!is_unsupported_ads_error(&std::io::Error::from(
            std::io::ErrorKind::PermissionDenied
        )));
        assert!(!is_unsupported_ads_error(&std::io::Error::from(
            std::io::ErrorKind::NotFound
        )));
        assert!(!is_unsupported_ads_error(
            &std::io::Error::from_raw_os_error(5)
        ));
    }
}
