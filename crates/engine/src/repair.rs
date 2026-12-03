//! Replace damaged bytes using the validator of a previously completed representation.

use crate::http::{ContentCoding, Source};
use crate::ranges::{self, StagedFile};
use crate::{DownloadEngine, EngineError, Result, TransferStatus};
use std::collections::HashMap;
use std::io::SeekFrom;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

pub use crate::ranges::ResumeMetadata;

const OVERLAP: u64 = 64;

impl DownloadEngine {
    pub fn completed_resume_metadata(&self, id: &str) -> Result<ResumeMetadata> {
        let state = self.inner.lock();
        let record = &state.job(id)?.record;
        if record.status != TransferStatus::Completed || record.output_superseded {
            return Err(EngineError::InvalidState(
                "transfer has no completed output",
            ));
        }
        let total = record
            .total
            .ok_or(EngineError::InvalidState("unknown file size"))?;
        ResumeMetadata::from_validators(total, &record.validators)
    }

    /// Repair the supplied half-open byte ranges and atomically replace the file.
    pub async fn repair_damaged_ranges(
        &self,
        completed: &Path,
        url: &str,
        metadata: &ResumeMetadata,
        damaged: &[Range<u64>],
    ) -> Result<()> {
        self.repair_ranges(completed, url, metadata, damaged, OVERLAP)
            .await
    }

    /// Repair exact half-open ranges from the representation identified by a strong ETag.
    pub async fn repair_exact_damaged_ranges(
        &self,
        completed: &Path,
        url: &str,
        metadata: &ResumeMetadata,
        damaged: &[Range<u64>],
    ) -> Result<()> {
        if !damaged.is_empty() && !metadata.validators().has_strong_etag() {
            return Err(EngineError::InvalidResponse(
                "exact repair requires the saved strong ETag",
            ));
        }
        self.repair_ranges(completed, url, metadata, damaged, 0)
            .await
    }

    async fn repair_ranges(
        &self,
        completed: &Path,
        url: &str,
        metadata: &ResumeMetadata,
        damaged: &[Range<u64>],
        overlap: u64,
    ) -> Result<()> {
        let damaged = merged_ranges(damaged, metadata.total_bytes)?;
        if damaged.is_empty() {
            return Ok(());
        }
        let http = Arc::clone(&self.inner.http.read().unwrap());
        let source = Source::new(url, &HashMap::new(), None, http.allow_loopback)?;
        let _output = self.inner.outputs.lock().await;
        let original = fs::symlink_metadata(completed).await?;
        if !original.is_file()
            || crate::output::is_reparse_point(&original)
            || original.len() != metadata.total_bytes
        {
            return Err(EngineError::InvalidState(
                "completed file does not match its saved size",
            ));
        }
        let parent = completed
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let (stage, mut working) = StagedFile::create(parent).await?;
        let mut existing = File::open(completed).await?;
        if tokio::io::copy(&mut existing, &mut working).await? != metadata.total_bytes {
            return Err(EngineError::FileChanged);
        }
        drop(existing);
        for (index, bad) in damaged.iter().enumerate() {
            let preceding_end = index.checked_sub(1).map_or(0, |index| damaged[index].end);
            let following_start = damaged
                .get(index + 1)
                .map_or(metadata.total_bytes, |range| range.start);
            let range = bad.start.saturating_sub(overlap).max(preceding_end)
                ..bad.end.saturating_add(overlap).min(following_start);
            let response = ranges::validated_range(&http, &source, metadata, range.clone()).await?;
            let mut received = ContentCoding::Identity.reader(response, Vec::new());
            working.seek(SeekFrom::Start(range.start)).await?;
            check_overlap(&mut working, &mut received, bad.start - range.start).await?;
            {
                let mut damaged_bytes = (&mut received).take(bad.end - bad.start);
                if tokio::io::copy(&mut damaged_bytes, &mut working).await? != bad.end - bad.start {
                    return Err(EngineError::InvalidResponse("incomplete repair body"));
                }
            }
            working.flush().await?;
            working.seek(SeekFrom::Start(bad.end)).await?;
            check_overlap(&mut working, &mut received, range.end - bad.end).await?;
            if received.read(&mut [0_u8; 1]).await? != 0 {
                return Err(EngineError::InvalidResponse("oversized repair body"));
            }
        }
        working.set_permissions(original.permissions()).await?;
        working.sync_all().await?;
        drop(working);
        #[cfg(windows)]
        copy_zone_identifier(completed, stage.path()).await?;
        let current = fs::symlink_metadata(completed).await?;
        if !current.is_file()
            || crate::output::is_reparse_point(&current)
            || current.len() != original.len()
            || current.modified().ok() != original.modified().ok()
        {
            return Err(EngineError::FileChanged);
        }
        stage.publish(completed, true).await
    }
}

#[cfg(windows)]
async fn copy_zone_identifier(from: &Path, to: &Path) -> Result<()> {
    let stream = |path: &Path| {
        let mut name = path.as_os_str().to_owned();
        name.push(":Zone.Identifier");
        std::path::PathBuf::from(name)
    };
    let mut source = match File::open(stream(from)).await {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let mut target = File::create(stream(to)).await?;
    tokio::io::copy(&mut source, &mut target).await?;
    target.sync_all().await?;
    Ok(())
}

async fn check_overlap(
    file: &mut File,
    received: &mut (impl tokio::io::AsyncRead + Unpin),
    size: u64,
) -> Result<()> {
    let mut local = [0_u8; OVERLAP as usize];
    let mut remote = [0_u8; OVERLAP as usize];
    let size = size as usize;
    file.read_exact(&mut local[..size]).await?;
    received.read_exact(&mut remote[..size]).await?;
    if local[..size] != remote[..size] {
        return Err(EngineError::FileChanged);
    }
    Ok(())
}

fn merged_ranges(ranges: &[Range<u64>], size: u64) -> Result<Vec<Range<u64>>> {
    let mut ranges = ranges.to_vec();
    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<Range<u64>> = Vec::new();
    for range in ranges {
        if range.start >= range.end || range.end > size {
            return Err(EngineError::InvalidRequest(
                "damaged byte range is outside the file".into(),
            ));
        }
        if let Some(last) = merged.last_mut().filter(|last| range.start <= last.end) {
            last.end = last.end.max(range.end);
        } else {
            merged.push(range);
        }
    }
    Ok(merged)
}
