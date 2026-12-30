//! Multi-mirror striped downloading and ETag-free CDN byte-range identity verification.
//!
//! Author: Mohamed Sayed
//! Publisher: CipherVaults

use crate::http::{
    content_range, ensure_identity, request_error, status_error, FetchProfile, Http, ProbeMode,
    RequestMethod, Source, Validators,
};
use crate::{EngineError, Result};
use reqwest::StatusCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Number of bytes sampled from the start and end of a file when comparing
/// mirrors whose ETags are missing, weak, or differ across CDNs.
pub const SAMPLE_WINDOW_BYTES: u64 = 4096;

/// Consecutive errors before a non-primary mirror is disabled for the run.
pub const MAX_MIRROR_CONSECUTIVE_ERRORS: u32 = 3;

const SAMPLE_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// Outcome of verifying a candidate mirror against the primary representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MirrorVerifyOutcome {
    /// Both primary and candidate share an identical strong ETag and file size.
    StrongEtagMatch,
    /// ETags were missing, weak, or differed, and head+tail byte samples matched.
    ByteSampleMatch,
    /// Candidate reported a different file size than the primary source.
    SizeMismatch,
    /// Candidate does not advertise byte-range support.
    RangesUnsupported,
    /// Head or tail sample bytes differed from the primary representation.
    ContentMismatch,
    /// Candidate probe or sample request failed.
    ProbeFailed,
}

/// Point-in-time health status for a mirror in an active striped pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorHealth {
    pub url: String,
    pub is_primary: bool,
    pub active_workers: usize,
    pub consecutive_errors: u32,
    pub total_errors: u32,
    pub disabled: bool,
    pub cooling_down: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ByteSample {
    pub head: Vec<u8>,
    pub tail: Option<Vec<u8>>,
}

pub(crate) struct VerifiedMirror {
    pub source: Source,
    pub validators: Validators,
}

/// Inclusive byte range `(start, end)`.
pub type ByteRange = (u64, u64);

/// Compute disjoint head and optional tail inclusive byte ranges for identity verification.
pub fn sample_ranges(total: u64) -> Option<(ByteRange, Option<ByteRange>)> {
    if total == 0 {
        return None;
    }
    let head_end = total.min(SAMPLE_WINDOW_BYTES) - 1;
    let tail = if total > SAMPLE_WINDOW_BYTES {
        let tail_start = (total - SAMPLE_WINDOW_BYTES).max(head_end + 1);
        Some((tail_start, total - 1))
    } else {
        None
    };
    Some(((0, head_end), tail))
}

async fn fetch_exact_range(
    http: &Http,
    source: &Source,
    profile: FetchProfile,
    range: (u64, u64),
    expected_total: u64,
) -> Result<Vec<u8>> {
    let expected_len = usize::try_from(range.1 - range.0 + 1)
        .map_err(|_| EngineError::InvalidResponse("sample range too large"))?;
    let mut response = http
        .request(source, profile, RequestMethod::Get, Some(range), None)
        .await?;
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err(status_error(&response));
    }
    ensure_identity(&response)?;
    if content_range(&response, range.0, range.1)? != Some(expected_total) {
        return Err(EngineError::InvalidResponse(
            "mirror sample Content-Range mismatch",
        ));
    }
    let mut bytes = Vec::with_capacity(expected_len);
    let deadline = tokio::time::Instant::now() + SAMPLE_READ_TIMEOUT;
    while bytes.len() <= expected_len {
        let chunk = tokio::time::timeout_at(deadline, response.chunk())
            .await
            .map_err(|_| EngineError::InvalidResponse("mirror sample timed out"))?
            .map_err(request_error)?;
        let Some(chunk) = chunk else {
            break;
        };
        if bytes.len() + chunk.len() > expected_len {
            return Err(EngineError::InvalidResponse(
                "mirror sample exceeded requested byte range",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.len() != expected_len {
        return Err(EngineError::InvalidResponse(
            "mirror sample returned truncated range",
        ));
    }
    Ok(bytes)
}

pub(crate) async fn fetch_byte_sample(
    http: &Http,
    source: &Source,
    profile: FetchProfile,
    total: u64,
) -> Result<ByteSample> {
    let Some((head_range, tail_range)) = sample_ranges(total) else {
        return Err(EngineError::InvalidResponse("empty file cannot be sampled"));
    };
    let head = fetch_exact_range(http, source, profile, head_range, total).await?;
    let tail = match tail_range {
        Some(range) => Some(fetch_exact_range(http, source, profile, range, total).await?),
        None => None,
    };
    Ok(ByteSample { head, tail })
}

/// Probe and verify a candidate mirror against the primary representation.
///
/// Uses strong ETag equality when both mirrors provide matching strong ETags,
/// and falls back to head+tail byte-range comparison when ETags are absent,
/// weak, or differ across CDNs.
pub(crate) async fn verify_mirror_candidate(
    http: &Http,
    primary_source: &Source,
    primary_validators: &Validators,
    primary_sample: &mut Option<ByteSample>,
    candidate_source: &Source,
    profile: FetchProfile,
    total: u64,
) -> (MirrorVerifyOutcome, Option<VerifiedMirror>) {
    let Ok(meta) = http
        .probe(candidate_source, profile, ProbeMode::HeadThenRange)
        .await
    else {
        return (MirrorVerifyOutcome::ProbeFailed, None);
    };
    if !meta.ranges {
        return (MirrorVerifyOutcome::RangesUnsupported, None);
    }
    if meta.total != Some(total) {
        return (MirrorVerifyOutcome::SizeMismatch, None);
    }
    let resolved_source = if meta.url != candidate_source.url {
        match candidate_source.for_isolated_mirror(meta.url.as_str(), http.allow_loopback) {
            Ok(source) => source,
            Err(_) => return (MirrorVerifyOutcome::ProbeFailed, None),
        }
    } else {
        candidate_source.clone()
    };

    if primary_validators.has_strong_etag()
        && meta.validators.has_strong_etag()
        && primary_validators.etag == meta.validators.etag
    {
        return (
            MirrorVerifyOutcome::StrongEtagMatch,
            Some(VerifiedMirror {
                source: resolved_source,
                validators: meta.validators,
            }),
        );
    }

    if primary_sample.is_none() {
        match fetch_byte_sample(http, primary_source, profile, total).await {
            Ok(sample) => *primary_sample = Some(sample),
            Err(_) => return (MirrorVerifyOutcome::ProbeFailed, None),
        }
    }
    let candidate_sample = match fetch_byte_sample(http, &resolved_source, profile, total).await {
        Ok(sample) => sample,
        Err(_) => return (MirrorVerifyOutcome::ProbeFailed, None),
    };
    if primary_sample.as_ref() == Some(&candidate_sample) {
        (
            MirrorVerifyOutcome::ByteSampleMatch,
            Some(VerifiedMirror {
                source: resolved_source,
                validators: meta.validators,
            }),
        )
    } else {
        (MirrorVerifyOutcome::ContentMismatch, None)
    }
}

struct MirrorEntry {
    source: Source,
    validators: Validators,
    is_primary: bool,
    active_workers: usize,
    consecutive_errors: u32,
    total_errors: u32,
    cooldown_until: Option<Instant>,
    disabled: bool,
}

impl MirrorEntry {
    fn is_healthy(&self, now: Instant) -> bool {
        !self.disabled && self.cooldown_until.is_none_or(|until| now >= until)
    }
}

/// Pool of verified mirrors supporting concurrent striped segment downloads
/// with per-mirror health tracking, cooldowns, and automatic demotion.
pub(crate) struct MirrorPool {
    entries: Mutex<Vec<MirrorEntry>>,
    cursor: AtomicUsize,
}

pub(crate) struct MirrorLease<'a> {
    pool: &'a MirrorPool,
    pub index: usize,
    pub source: Source,
    pub validators: Validators,
    pub is_primary: bool,
}

impl Drop for MirrorLease<'_> {
    fn drop(&mut self) {
        let mut entries = self.pool.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(self.index) {
            entry.active_workers = entry.active_workers.saturating_sub(1);
        }
    }
}

impl MirrorPool {
    pub(crate) fn new(primary_source: Source, primary_validators: Validators) -> Self {
        Self {
            entries: Mutex::new(vec![MirrorEntry {
                source: primary_source,
                validators: primary_validators,
                is_primary: true,
                active_workers: 0,
                consecutive_errors: 0,
                total_errors: 0,
                cooldown_until: None,
                disabled: false,
            }]),
            cursor: AtomicUsize::new(0),
        }
    }

    pub(crate) fn add_verified(&self, mirror: VerifiedMirror) {
        let mut entries = self.entries.lock().unwrap();
        if entries
            .iter()
            .any(|existing| existing.source.url == mirror.source.url)
        {
            return;
        }
        entries.push(MirrorEntry {
            source: mirror.source,
            validators: mirror.validators,
            is_primary: false,
            active_workers: 0,
            consecutive_errors: 0,
            total_errors: 0,
            cooldown_until: None,
            disabled: false,
        });
    }

    pub(crate) fn update_primary(&self, source: Source, validators: Validators) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(primary) = entries.first_mut() {
            primary.source = source;
            primary.validators = validators;
        }
    }

    pub(crate) fn update_validators(&self, index: usize, validators: Validators) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(index) {
            entry.validators = validators;
        }
    }

    pub(crate) fn has_other_healthy(&self, exclude_index: usize) -> bool {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .enumerate()
            .any(|(idx, entry)| idx != exclude_index && entry.is_healthy(now))
    }

    pub(crate) fn has_other_enabled(&self, exclude_index: usize) -> bool {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .enumerate()
            .any(|(idx, entry)| idx != exclude_index && !entry.disabled)
    }

    pub(crate) fn acquire(&self, exclude_index: Option<usize>) -> MirrorLease<'_> {
        let now = Instant::now();
        let mut entries = self.entries.lock().unwrap();
        let len = entries.len();
        let start = self.cursor.fetch_add(1, Ordering::Relaxed) % len;

        let pick = |allow_excluded: bool| -> Option<usize> {
            let mut best: Option<(usize, usize)> = None;
            for offset in 0..len {
                let idx = (start + offset) % len;
                if !allow_excluded && exclude_index == Some(idx) {
                    continue;
                }
                let entry = &entries[idx];
                if !entry.is_healthy(now) {
                    continue;
                }
                match best {
                    None => best = Some((idx, entry.active_workers)),
                    Some((_, best_load)) if entry.active_workers < best_load => {
                        best = Some((idx, entry.active_workers));
                    }
                    _ => {}
                }
            }
            best.map(|(idx, _)| idx)
        };

        let chosen = pick(false)
            .or_else(|| pick(true))
            .or_else(|| {
                entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| !e.disabled)
                    .min_by_key(|(_, e)| e.cooldown_until.unwrap_or(now))
                    .map(|(idx, _)| idx)
            })
            .unwrap_or(0);

        let entry = &mut entries[chosen];
        entry.active_workers += 1;
        MirrorLease {
            pool: self,
            index: chosen,
            source: entry.source.clone(),
            validators: entry.validators.clone(),
            is_primary: entry.is_primary,
        }
    }

    pub(crate) fn record_success(&self, index: usize) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(index) {
            entry.consecutive_errors = 0;
            entry.cooldown_until = None;
        }
    }

    pub(crate) fn record_failure(&self, index: usize, permanent: bool) {
        let mut entries = self.entries.lock().unwrap();
        if let Some(entry) = entries.get_mut(index) {
            entry.consecutive_errors = entry.consecutive_errors.saturating_add(1);
            entry.total_errors = entry.total_errors.saturating_add(1);
            if !entry.is_primary
                && (permanent || entry.consecutive_errors >= MAX_MIRROR_CONSECUTIVE_ERRORS)
            {
                entry.disabled = true;
                entry.cooldown_until = None;
            } else {
                let shift = (entry.consecutive_errors.saturating_sub(1)).min(4);
                let backoff = Duration::from_millis(500_u64 << shift);
                entry.cooldown_until = Some(Instant::now() + backoff);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn health_snapshot(&self) -> Vec<MirrorHealth> {
        let now = Instant::now();
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .map(|entry| MirrorHealth {
                url: entry.source.url.to_string(),
                is_primary: entry.is_primary,
                active_workers: entry.active_workers,
                consecutive_errors: entry.consecutive_errors,
                total_errors: entry.total_errors,
                disabled: entry.disabled,
                cooling_down: entry.cooldown_until.is_some_and(|until| now < until),
            })
            .collect()
    }
}
