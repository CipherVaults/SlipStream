use crate::http::{
    content_range, ensure_identity, status_error, ContentCoding, FetchProfile, Http, RequestMethod,
    Source, Validators,
};
use crate::{EngineError, Result};
use reqwest::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::path::{Path, PathBuf};
use tokio::fs::File;
use tokio::io::AsyncReadExt;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeMetadata {
    pub total_bytes: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

impl ResumeMetadata {
    pub(crate) fn from_validators(total_bytes: u64, validators: &Validators) -> Result<Self> {
        if validators.if_range().is_none() {
            return Err(no_validator());
        }
        Ok(Self {
            total_bytes,
            etag: validators.etag.clone(),
            last_modified: validators.last_modified.clone(),
        })
    }

    pub(crate) fn validators(&self) -> Validators {
        Validators {
            etag: self.etag.clone(),
            etag_present: self.etag.is_some(),
            etag_raw: None,
            last_modified: self.last_modified.clone(),
        }
    }
}

fn no_validator() -> EngineError {
    EngineError::InvalidResponse("remote ranges require a strong validator")
}

pub(crate) async fn discover(http: &Http, source: &Source) -> Result<ResumeMetadata> {
    let response = http
        .request(
            source,
            FetchProfile::default(),
            RequestMethod::Get,
            Some((0, 0)),
            None,
        )
        .await?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => {
            return Err(EngineError::InvalidResponse(
                "server did not provide byte ranges",
            ));
        }
        _ => return Err(status_error(&response)),
    }
    ensure_identity(&response)?;
    let total = content_range(&response, 0, 0)?.ok_or(EngineError::InvalidResponse(
        "remote ranges require a known total size",
    ))?;
    let metadata = ResumeMetadata::from_validators(total, &Validators::from_response(&response))?;
    read_bytes(response, 1).await?;
    Ok(metadata)
}

pub(crate) async fn validated_range(
    http: &Http,
    source: &Source,
    metadata: &ResumeMetadata,
    range: Range<u64>,
) -> Result<Response> {
    if range.start >= range.end || range.end > metadata.total_bytes {
        return Err(EngineError::InvalidRequest(
            "invalid remote byte range".into(),
        ));
    }
    let validators = metadata.validators();
    let if_range = validators.if_range().ok_or_else(no_validator)?;
    let response = http
        .request(
            source,
            FetchProfile::default(),
            RequestMethod::Get,
            Some((range.start, range.end - 1)),
            Some(if_range),
        )
        .await?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {}
        StatusCode::OK | StatusCode::PRECONDITION_FAILED | StatusCode::RANGE_NOT_SATISFIABLE => {
            return Err(EngineError::FileChanged);
        }
        _ => return Err(status_error(&response)),
    }
    ensure_identity(&response)?;
    if validators.changed(&response, true)
        || content_range(&response, range.start, range.end - 1)? != Some(metadata.total_bytes)
    {
        return Err(EngineError::FileChanged);
    }
    Ok(response)
}

pub(crate) async fn read_range(
    http: &Http,
    source: &Source,
    metadata: &ResumeMetadata,
    range: Range<u64>,
) -> Result<Vec<u8>> {
    let size = usize::try_from(range.end.saturating_sub(range.start))
        .map_err(|_| EngineError::InvalidRequest("byte range is too large".into()))?;
    let response = validated_range(http, source, metadata, range).await?;
    read_bytes(response, size).await
}

async fn read_bytes(response: Response, size: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(size);
    ContentCoding::Identity
        .reader(response, Vec::new())
        .take(size as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() != size {
        return Err(EngineError::InvalidResponse(
            "incomplete or oversized range body",
        ));
    }
    Ok(bytes)
}

pub(crate) struct StagedFile(PathBuf);

impl StagedFile {
    pub(crate) async fn create(directory: &Path) -> Result<(Self, File)> {
        let path = directory.join(format!(".{}.part", uuid::Uuid::new_v4()));
        tokio::task::spawn_blocking(move || {
            let file = std::fs::OpenOptions::new()
                .create_new(true)
                .read(true)
                .write(true)
                .open(&path)?;
            Ok((Self(path), File::from_std(file)))
        })
        .await?
    }

    #[cfg(windows)]
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    pub(crate) async fn publish(self, target: &Path, replace: bool) -> Result<()> {
        let target = target.to_owned();
        tokio::task::spawn_blocking(move || crate::output::move_file(&self.0, &target, replace))
            .await?
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
