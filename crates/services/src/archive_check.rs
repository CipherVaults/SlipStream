//! Verify ZIP entries without extraction and map damage to the engine's repair ranges.

use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
    ops::Range,
    path::Path,
    process::{Command, ExitStatus, Stdio},
};
use zip::{result::ZipError, ZipArchive};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipCheckReport {
    pub total_entries: usize,
    /// Half-open ranges suitable for DownloadEngine::repair_exact_damaged_ranges.
    pub damaged_ranges: Vec<Range<u64>>,
}

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error(transparent)]
    Zip(#[from] ZipError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("invalid ZIP layout: {0}")]
    Layout(&'static str),
    #[error("7-Zip integrity test failed with {0}")]
    SevenZip(ExitStatus),
}

struct Entry {
    start: u64,
    payload_end: u64,
    has_descriptor: bool,
    crc: u32,
    compressed_size: u64,
    size: u64,
    damaged: bool,
}

pub fn verify_zip_entries(path: impl AsRef<Path>) -> Result<ZipCheckReport, ArchiveError> {
    verify_zip_reader(BufReader::new(File::open(path)?))
}

pub fn verify_zip_reader(reader: impl Read + Seek) -> Result<ZipCheckReport, ArchiveError> {
    let mut archive = ZipArchive::new(reader)?;
    if archive.has_duplicate_names() {
        return Err(ArchiveError::Layout(
            "duplicate central-directory entry names",
        ));
    }
    let total_entries = archive.len();
    let central_start = archive.central_directory_start();
    let mut entries = Vec::with_capacity(total_entries);
    let mut buffer = [0; 32 * 1024];

    for index in 0..total_entries {
        let file = archive.by_index_raw(index)?;
        let start = file.header_start();
        let data_start = file
            .data_start()
            .ok_or(ArchiveError::Layout("unknown data start"))?;
        let compressed_size = file.compressed_size();
        let payload_end = data_start
            .checked_add(compressed_size)
            .filter(|&end| end <= central_start)
            .ok_or(ArchiveError::Layout(
                "entry extends into the central directory",
            ))?;
        let mut entry = Entry {
            start,
            payload_end,
            compressed_size,
            size: file.size(),
            crc: file.crc32(),
            has_descriptor: file.flags().is_using_data_descriptor(),
            damaged: false,
        };
        drop(file);
        let file = archive.by_index(index)?;
        let mut limited = file.take(entry.size.saturating_add(1));
        let mut crc = crc32fast::Hasher::new();
        let mut length = 0;
        loop {
            match limited.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    crc.update(&buffer[..count]);
                    length += count as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::InvalidData
                            | io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::InvalidInput
                            | io::ErrorKind::Other
                    ) =>
                {
                    // The ZIP decoder reports CRC and deflate errors through std::io::Read.
                    entry.damaged = true;
                    break;
                }
                Err(error) => return Err(error.into()),
            }
        }
        entry.damaged |= length != entry.size || crc.finalize() != entry.crc;
        entries.push(entry);
    }

    entries.sort_unstable_by_key(|entry| entry.start);
    let mut reader = archive.into_inner();
    let mut damaged_ranges = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let next = entries
            .get(index + 1)
            .map_or(central_start, |item| item.start);
        if entry.payload_end > next {
            return Err(ArchiveError::Layout("overlapping local entries"));
        }
        let (end, descriptor_damaged) = if entry.has_descriptor {
            descriptor_end(&mut reader, entry, next)?
        } else {
            (entry.payload_end, false)
        };
        if entry.damaged || descriptor_damaged {
            damaged_ranges.push(entry.start..end);
        }
    }
    Ok(ZipCheckReport {
        total_entries,
        damaged_ranges,
    })
}

fn descriptor_end(
    reader: &mut (impl Read + Seek),
    entry: &Entry,
    next: u64,
) -> Result<(u64, bool), ArchiveError> {
    const SIGNATURE: &[u8] = b"PK\x07\x08";
    let available = next - entry.payload_end;
    let mut bytes = [0; 24];
    let read = available.min(bytes.len() as u64) as usize;
    reader.seek(SeekFrom::Start(entry.payload_end))?;
    reader.read_exact(&mut bytes[..read])?;
    let bytes = &bytes[..read];
    let signature = bytes.starts_with(SIGNATURE);
    let mut exact = None;
    for (size, signed, wide) in [
        (12, false, false),
        (16, true, false),
        (20, false, true),
        (24, true, true),
    ] {
        if bytes.len() < size
            || (signed && !signature)
            || (!wide && (entry.compressed_size > u32::MAX.into() || entry.size > u32::MAX.into()))
        {
            continue;
        }
        let offset = usize::from(signed) * 4;
        let fields = &bytes[offset..size];
        let crc = u32::from_le_bytes(fields[..4].try_into().unwrap());
        let size_matches = if wide {
            fields[4..12] == entry.compressed_size.to_le_bytes()
                && fields[12..20] == entry.size.to_le_bytes()
        } else {
            fields[4..8] == (entry.compressed_size as u32).to_le_bytes()
                && fields[8..12] == (entry.size as u32).to_le_bytes()
        };
        if size_matches && crc == entry.crc {
            if available == size as u64 {
                return Ok((next, false));
            }
            if exact.replace(size).is_some() {
                return Err(ArchiveError::Layout("ambiguous data descriptor length"));
            }
        }
    }
    if let Some(size) = exact {
        return Ok((entry.payload_end + size as u64, false));
    }
    if matches!(available, 12 | 16 | 20 | 24) {
        return Ok((next, true));
    }
    Err(ArchiveError::Layout(
        "cannot determine damaged data descriptor length",
    ))
}

/// Execute the configured 7-Zip binary directly, passing the archive as a single path argument.
pub fn verify_with_7z(
    seven_zip_path: impl AsRef<Path>,
    archive_path: impl AsRef<Path>,
) -> Result<(), ArchiveError> {
    let executable = seven_zip_path.as_ref().canonicalize()?;
    #[cfg(windows)]
    if !executable
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "expected a 7-Zip executable").into(),
        );
    }
    let archive = archive_path.as_ref().canonicalize()?;
    if archive
        .file_name()
        .is_some_and(|name| name.to_string_lossy().contains(['*', '?']))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "archive path contains a wildcard",
        )
        .into());
    }
    let status = Command::new(executable)
        .arg("t")
        .arg("--")
        .arg(archive)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(ArchiveError::SevenZip(status))
    }
}
