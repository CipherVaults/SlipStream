//! Preview a ZIP with small conditional reads, then extract only selected entries.

mod format;

use crate::http::{ContentCoding, Source};
use crate::ranges::{self, ResumeMetadata, StagedFile};
use crate::{DownloadEngine, EngineError, Result};
use async_compression::tokio::bufread::DeflateDecoder;
use format::{invalid, End, Entry, MAX_TAIL};
use futures_util::{stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
pub use tokio_util::sync::CancellationToken;

const MAX_EXTRACTED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_EXPANSION_RATIO: u64 = 1000;
const MIN_EXPANSION_ALLOWANCE: u64 = 64 * 1024;

pub struct RemoteZipExtractOptions {
    pub max_uncompressed_bytes: u64,
    pub cancel: CancellationToken,
}

impl Default for RemoteZipExtractOptions {
    fn default() -> Self {
        Self {
            max_uncompressed_bytes: MAX_EXTRACTED_BYTES,
            cancel: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteZipEntry {
    pub name: String,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub method: u16,
    pub local_header_offset: u64,
    pub crc32: u32,
}

pub struct RemoteZipPreview {
    source: Source,
    metadata: ResumeMetadata,
    entries: Vec<Entry>,
}

impl RemoteZipPreview {
    pub fn entries(&self) -> impl ExactSizeIterator<Item = &RemoteZipEntry> {
        self.entries.iter().map(|entry| &entry.info)
    }

    pub fn metadata(&self) -> &ResumeMetadata {
        &self.metadata
    }
}

impl DownloadEngine {
    pub async fn probe_remote_zip(&self, url: &str) -> Result<RemoteZipPreview> {
        let http = Arc::clone(&self.inner.http.read().unwrap());
        let source = Source::new(url, &HashMap::new(), None, http.allow_loopback)?;
        let metadata = ranges::discover(&http, &source).await?;
        let total = metadata.total_bytes;
        let tail_start = total.saturating_sub(MAX_TAIL);
        let tail = ranges::read_range(&http, &source, &metadata, tail_start..total).await?;
        let end = End::parse(&tail, total)?;
        let remote_header;
        let zip64 = if let Some(offset) = end.zip64_offset {
            if let Some(header) = tail_slice(&tail, tail_start, offset..offset + 56) {
                Some(header)
            } else {
                remote_header =
                    ranges::read_range(&http, &source, &metadata, offset..offset + 56).await?;
                Some(remote_header.as_slice())
            }
        } else {
            None
        };
        let directory = end.directory(zip64)?;
        let bytes = if directory.range.is_empty() {
            Vec::new()
        } else if let Some(slice) = tail_slice(&tail, tail_start, directory.range.clone()) {
            slice.to_vec()
        } else {
            ranges::read_range(&http, &source, &metadata, directory.range.clone()).await?
        };
        let entries = directory.parse(&bytes)?;
        stream::iter(0..entries.len())
            .map(|index| {
                let entry = &entries[index];
                let (http, source, metadata, tail) = (&*http, &source, &metadata, &tail);
                // The directory cannot describe the local extra-field lengths.
                async move {
                    let offset = entry.info.local_header_offset;
                    let fixed = offset..offset + 30;
                    if let Some(header) = tail_slice(tail, tail_start, fixed.clone()) {
                        let (fields_end, _) = entry.local_lengths(header)?;
                        if let Some(fields) = tail_slice(tail, tail_start, offset + 30..fields_end)
                        {
                            entry.validate_local(header, fields)?;
                        }
                    } else if entry.needs_local_bounds() {
                        let header = ranges::read_range(http, source, metadata, fixed).await?;
                        entry.local_lengths(&header)?;
                    }
                    Ok::<_, EngineError>(())
                }
            })
            .buffer_unordered(8)
            .try_for_each(|()| async { Ok(()) })
            .await?;
        Ok(RemoteZipPreview {
            source,
            metadata,
            entries,
        })
    }

    /// Extract the named files without overwriting existing outputs.
    pub async fn fetch_remote_zip_entries(
        &self,
        preview: &RemoteZipPreview,
        selected: &[String],
        target_dir: &Path,
    ) -> Result<Vec<PathBuf>> {
        self.fetch_remote_zip_entries_with_options(
            preview,
            selected,
            target_dir,
            &RemoteZipExtractOptions::default(),
            |_| {},
        )
        .await
    }

    /// Report each published entry so a caller can keep track of partial success.
    pub async fn fetch_remote_zip_entries_with_options(
        &self,
        preview: &RemoteZipPreview,
        selected: &[String],
        target_dir: &Path,
        options: &RemoteZipExtractOptions,
        mut published: impl FnMut(&str),
    ) -> Result<Vec<PathBuf>> {
        check_cancel(&options.cancel)?;
        let index: HashMap<_, _> = preview
            .entries
            .iter()
            .map(|entry| (entry.info.name.as_str(), entry))
            .collect();
        let mut unique = HashSet::new();
        let selected = selected
            .iter()
            .filter(|name| unique.insert(name.as_str()))
            .map(|name| {
                let entry = index
                    .get(name.as_str())
                    .copied()
                    .ok_or_else(|| EngineError::NotFound(name.clone()))?;
                if !matches!(entry.info.method, 0 | 8) || entry.flags & (1 | 32 | 64 | 8192) != 0 {
                    return Err(EngineError::InvalidResponse(
                        "unsupported ZIP compression or encryption",
                    ));
                }
                Ok(entry)
            })
            .collect::<Result<Vec<_>>>()?;
        if selected.is_empty() {
            return Ok(Vec::new());
        }
        let declared = declared_budget(
            selected.iter().map(|entry| &entry.info),
            options.max_uncompressed_bytes,
        )?;
        fs::create_dir_all(target_dir).await?;
        let root = fs::canonicalize(target_dir).await?;
        let volume = root.clone();
        let available =
            tokio::task::spawn_blocking(move || crate::output::available_disk_space(&volume))
                .await??;
        if declared > available {
            return Err(EngineError::InvalidState(
                "Insufficient disk space to extract the selected ZIP entries",
            ));
        }
        #[cfg(windows)]
        let mark = self
            .inner
            .mark_downloads
            .load(std::sync::atomic::Ordering::Relaxed);
        let http = Arc::clone(&self.inner.http.read().unwrap());
        let mut outputs = Vec::with_capacity(selected.len());
        let mut remaining = options.max_uncompressed_bytes;
        for entry in selected {
            check_cancel(&options.cancel)?;
            let (path, directory) = extraction_path(&root, &entry.info.name).await?;
            if !directory {
                let parent = path.parent().ok_or_else(invalid)?;
                let (staged, mut file) = StagedFile::create(parent).await?;
                let result = stage_entry(
                    &http,
                    preview,
                    entry,
                    &mut file,
                    &mut remaining,
                    &options.cancel,
                )
                .await;
                drop(file);
                result?;
                #[cfg(windows)]
                {
                    if mark {
                        let origin =
                            crate::storage::redact_request_url(preview.source.url.as_str());
                        crate::output::mark_of_the_web(staged.path(), &origin, None)?;
                    }
                }
                {
                    let _output = until_cancelled(&options.cancel, async {
                        Ok(self.inner.outputs.lock().await)
                    })
                    .await?;
                    check_cancel(&options.cancel)?;
                    staged.publish(&path, false).await?;
                }
            }
            published(&entry.info.name);
            outputs.push(path);
        }
        Ok(outputs)
    }
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(EngineError::Interrupted)
    } else {
        Ok(())
    }
}

async fn until_cancelled<T>(
    cancel: &CancellationToken,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(EngineError::Interrupted),
        result = work => result,
    }
}

fn expansion_limit(entry: &RemoteZipEntry) -> u64 {
    entry
        .compressed_size
        .saturating_mul(MAX_EXPANSION_RATIO)
        .max(MIN_EXPANSION_ALLOWANCE)
}

fn budget_exceeded() -> EngineError {
    EngineError::InvalidResponse("selected ZIP entries exceed the uncompressed byte budget")
}

fn ratio_exceeded() -> EngineError {
    EngineError::InvalidResponse("ZIP entry exceeds the allowed compression ratio")
}

fn declared_budget<'a>(
    entries: impl IntoIterator<Item = &'a RemoteZipEntry>,
    maximum: u64,
) -> Result<u64> {
    let mut total = 0_u64;
    for entry in entries {
        total = total
            .checked_add(entry.uncompressed_size)
            .filter(|&total| total <= maximum)
            .ok_or_else(budget_exceeded)?;
        if entry.uncompressed_size > expansion_limit(entry) {
            return Err(ratio_exceeded());
        }
    }
    Ok(total)
}

async fn stage_entry(
    http: &crate::http::Http,
    preview: &RemoteZipPreview,
    entry: &Entry,
    file: &mut fs::File,
    remaining: &mut u64,
    cancel: &CancellationToken,
) -> Result<()> {
    let offset = entry.info.local_header_offset;
    let header = until_cancelled(
        cancel,
        ranges::read_range(
            http,
            &preview.source,
            &preview.metadata,
            offset..offset + 30,
        ),
    )
    .await?;
    let (start, end) = entry.local_lengths(&header)?;
    let fields = until_cancelled(
        cancel,
        ranges::read_range(http, &preview.source, &preview.metadata, offset + 30..start),
    )
    .await?;
    entry.validate_local(&header, &fields)?;
    if end > start {
        let response = until_cancelled(
            cancel,
            ranges::validated_range(http, &preview.source, &preview.metadata, start..end),
        )
        .await?;
        let body = ContentCoding::Identity.reader(response, Vec::new());
        let mut body = body.take(end - start + 1);
        if entry.info.method == 8 {
            let mut decoder = DeflateDecoder::new(BufReader::new(&mut body));
            extract_body(&mut decoder, file, &entry.info, remaining, cancel).await?;
            let mut decoded_input = decoder.into_inner();
            until_cancelled(cancel, async {
                if !decoded_input.fill_buf().await?.is_empty() {
                    return Err(invalid());
                }
                Ok(())
            })
            .await?;
        } else {
            extract_body(&mut body, file, &entry.info, remaining, cancel).await?;
        }
        if body.limit() != 1 {
            return Err(invalid());
        }
    } else if entry.info.method != 0 || entry.info.uncompressed_size != 0 || entry.info.crc32 != 0 {
        return Err(invalid());
    }
    check_cancel(cancel)?;
    file.flush().await?;
    file.sync_all().await?;
    Ok(())
}

fn tail_slice(bytes: &[u8], start: u64, range: Range<u64>) -> Option<&[u8]> {
    let first = usize::try_from(range.start.checked_sub(start)?).ok()?;
    let last = usize::try_from(range.end.checked_sub(start)?).ok()?;
    bytes.get(first..last)
}

async fn extraction_path(root: &Path, name: &str) -> Result<(PathBuf, bool)> {
    let directory = name.ends_with('/');
    let relative = name.strip_suffix('/').unwrap_or(name);
    let path = slipstream_protocol::safe_join_under(root, relative)?;
    let parent = if directory {
        &path
    } else {
        path.parent().ok_or_else(invalid)?
    };
    let mut current = root.to_path_buf();
    for part in parent
        .strip_prefix(root)
        .map_err(|_| invalid())?
        .components()
    {
        current.push(part);
        match fs::create_dir(&current).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        let info = fs::symlink_metadata(&current).await?;
        if !info.is_dir() || crate::output::is_reparse_point(&info) {
            return Err(EngineError::InvalidState(
                "ZIP output parent is not a regular directory",
            ));
        }
    }
    Ok((path, directory))
}

async fn extract_body(
    reader: &mut (impl AsyncRead + Unpin),
    output: &mut fs::File,
    entry: &RemoteZipEntry,
    aggregate_remaining: &mut u64,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut crc = crc32fast::Hasher::new();
    let mut remaining = entry.uncompressed_size;
    let mut ratio_remaining = expansion_limit(entry);
    let mut buffer = [0; 32 * 1024];
    loop {
        let size = until_cancelled(cancel, async { Ok(reader.read(&mut buffer).await?) }).await?;
        if size == 0 {
            break;
        }
        ratio_remaining = ratio_remaining
            .checked_sub(size as u64)
            .ok_or_else(ratio_exceeded)?;
        *aggregate_remaining = aggregate_remaining
            .checked_sub(size as u64)
            .ok_or_else(budget_exceeded)?;
        remaining = remaining
            .checked_sub(size as u64)
            .ok_or(EngineError::InvalidResponse(
                "ZIP entry exceeds its declared uncompressed size",
            ))?;
        crc.update(&buffer[..size]);
        output.write_all(&buffer[..size]).await?;
    }
    if remaining != 0 || crc.finalize() != entry.crc32 {
        return Err(EngineError::ChecksumMismatch("ZIP CRC-32 or entry length"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(compressed_size: u64, uncompressed_size: u64) -> RemoteZipEntry {
        RemoteZipEntry {
            name: "fixture".into(),
            method: 8,
            local_header_offset: 0,
            crc32: 0,
            compressed_size,
            uncompressed_size,
        }
    }

    #[test]
    fn zip_declared_budget_checks_integer_overflow_and_expansion_ratio() {
        let first = entry(u64::MAX, u64::MAX);
        let second = entry(1, 1);
        assert!(matches!(
            declared_budget([&first, &second], u64::MAX),
            Err(EngineError::InvalidResponse(
                "selected ZIP entries exceed the uncompressed byte budget"
            ))
        ));
        let high_expansion = entry(8, MIN_EXPANSION_ALLOWANCE + 1);
        assert!(matches!(
            declared_budget([&high_expansion], MAX_EXTRACTED_BYTES),
            Err(EngineError::InvalidResponse(
                "ZIP entry exceeds the allowed compression ratio"
            ))
        ));
    }

    #[tokio::test]
    async fn zip_actual_output_is_bounded_before_the_excess_write() {
        for (info, budget, expected) in [
            (
                entry(100, 128),
                128 * 1024,
                "ZIP entry exceeds its declared uncompressed size",
            ),
            (
                entry(100, 1024),
                128,
                "selected ZIP entries exceed the uncompressed byte budget",
            ),
            (
                entry(1, 128 * 1024),
                128 * 1024,
                "ZIP entry exceeds the allowed compression ratio",
            ),
        ] {
            let (_staged, mut file) = StagedFile::create(&std::env::temp_dir()).await.unwrap();
            let mut remaining = budget;
            let mut output = tokio::io::repeat(0).take(96 * 1024);
            let error = extract_body(
                &mut output,
                &mut file,
                &info,
                &mut remaining,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(matches!(error, EngineError::InvalidResponse(message) if message == expected));
            file.flush().await.unwrap();
            assert!(
                file.metadata().await.unwrap().len()
                    <= info
                        .uncompressed_size
                        .min(budget)
                        .min(expansion_limit(&info))
            );
        }
    }
}
