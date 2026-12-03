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
        let _output = self.inner.outputs.lock().await;
        fs::create_dir_all(target_dir).await?;
        let root = fs::canonicalize(target_dir).await?;
        let mark = self
            .inner
            .mark_downloads
            .load(std::sync::atomic::Ordering::Relaxed);
        let http = Arc::clone(&self.inner.http.read().unwrap());
        let mut outputs = Vec::with_capacity(selected.len());
        for entry in selected {
            let (path, directory) = extraction_path(&root, &entry.info.name).await?;
            if !directory {
                let parent = path.parent().ok_or_else(invalid)?;
                let (staged, mut file) = StagedFile::create(parent).await?;
                let offset = entry.info.local_header_offset;
                let header = ranges::read_range(
                    &http,
                    &preview.source,
                    &preview.metadata,
                    offset..offset + 30,
                )
                .await?;
                let (start, end) = entry.local_lengths(&header)?;
                let fields = ranges::read_range(
                    &http,
                    &preview.source,
                    &preview.metadata,
                    offset + 30..start,
                )
                .await?;
                entry.validate_local(&header, &fields)?;
                if end > start {
                    let response = ranges::validated_range(
                        &http,
                        &preview.source,
                        &preview.metadata,
                        start..end,
                    )
                    .await?;
                    let body = ContentCoding::Identity.reader(response, Vec::new());
                    let mut body = body.take(end - start + 1);
                    if entry.info.method == 8 {
                        let mut decoder = DeflateDecoder::new(BufReader::new(&mut body));
                        extract_body(&mut decoder, &mut file, &entry.info).await?;
                        if !decoder.into_inner().fill_buf().await?.is_empty() {
                            return Err(invalid());
                        }
                    } else {
                        extract_body(&mut body, &mut file, &entry.info).await?;
                    }
                    if body.limit() != 1 {
                        return Err(invalid());
                    }
                } else if entry.info.method != 0
                    || entry.info.uncompressed_size != 0
                    || entry.info.crc32 != 0
                {
                    return Err(invalid());
                }
                file.flush().await?;
                file.sync_all().await?;
                drop(file);
                #[cfg(windows)]
                {
                    let mut origin = preview.source.url.clone();
                    origin.set_query(None);
                    origin.set_fragment(None);
                    if mark {
                        crate::output::mark_of_the_web(staged.path(), origin.as_str(), None)?;
                    }
                }
                staged.publish(&path, false).await?;
            }
            outputs.push(path);
        }
        Ok(outputs)
    }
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
) -> Result<()> {
    let mut crc = crc32fast::Hasher::new();
    let mut remaining = entry.uncompressed_size;
    let mut buffer = [0; 32 * 1024];
    loop {
        let size = reader.read(&mut buffer).await?;
        if size == 0 {
            break;
        }
        remaining = remaining.checked_sub(size as u64).ok_or_else(invalid)?;
        crc.update(&buffer[..size]);
        output.write_all(&buffer[..size]).await?;
    }
    if remaining != 0 || crc.finalize() != entry.crc32 {
        return Err(EngineError::ChecksumMismatch("ZIP CRC-32 or entry length"));
    }
    Ok(())
}
