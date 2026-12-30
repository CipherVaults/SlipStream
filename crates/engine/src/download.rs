use crate::browser_replay::{self, Replay};
use crate::http::{
    connect_rtt_ms, observed_connection, protocol, ContentCoding, FetchProfile, GetOutcome, Http,
    ProbeMode, RestartReason, Source, Validators,
};
use crate::limiter::Limiter;
use crate::mirrors::{self, MirrorLease, MirrorPool};
use crate::output;
use crate::sites::{self, ResolvedProbe};
use crate::storage::{DurableProgress, Record, Segment, Segments};
use crate::{EngineError, EngineEvent, Inner, Result, SegmentState, TransferStatus};
use chrono::Utc;
use futures_util::stream::{FuturesUnordered, StreamExt};
use reqwest::{header::AUTHORIZATION, Response, StatusCode};
use std::collections::HashSet;
use std::future::Future;
use std::io::{self, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::fs::{File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::{watch, Mutex as AsyncMutex, OwnedMutexGuard};
use tokio::time::Instant;
use url::Url;

const SPLIT_THRESHOLD: u64 = 512 * 1024;
const WRITE_SIZE: usize = 16 * 1024;
const CHECKPOINT_BYTES: u64 = 4 * 1024 * 1024;
const _: () = assert!(WRITE_SIZE as u64 <= SPLIT_THRESHOLD / 2);
const RETRIES: u32 = 6;
const RESTARTS: usize = 3;
const MAX_LINK_REFRESHES: usize = 8;
const SLOW_SAMPLE: Duration = Duration::from_secs(1);

/// Snapshot of an active segment considered for tail-segment work stealing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitCandidate {
    pub index: u8,
    pub cursor: u64,
    pub reserved_end: u64,
    pub end: u64,
    /// Measured throughput in bytes/sec (`None` when not yet measured; `Some(0)`
    /// indicates a measured stalled worker and is treated as `1 B/s`).
    pub speed_bps: Option<u64>,
}

/// Selected donor segment and byte split offset for speed-weighted tail splitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SplitDecision {
    pub donor_index: u8,
    pub split_point: u64,
}

/// Select the active segment with the longest estimated time remaining
/// (`ETA = remaining_bytes / effective_speed`, defaulting unmeasured segments to
/// the average measured active worker speed and treating measured `0 B/s` as
/// `1 B/s`) and compute a proportional split point weighted by
/// `(existing_speed, stealing_speed)`.
///
/// The split point is strictly clamped so the existing worker keeps at least its
/// active write reservation and `WRITE_SIZE`, and the stealing worker receives at
/// least `WRITE_SIZE`. Donors whose active write reservation leaves no splittable
/// room (`min_lower > max_lower`) are skipped before selecting the donor.
pub fn select_speed_weighted_split(
    candidates: &[SplitCandidate],
    all_active_speeds: &[u64],
    stealing_speed_bps: Option<u64>,
) -> Option<SplitDecision> {
    let eligible: Vec<&SplitCandidate> = candidates
        .iter()
        .filter(|c| {
            if c.end <= c.cursor {
                return false;
            }
            let remaining = c.end - c.cursor;
            if remaining < SPLIT_THRESHOLD {
                return false;
            }
            let min_lower = c
                .reserved_end
                .saturating_sub(c.cursor)
                .max(WRITE_SIZE as u64);
            let max_lower = remaining.saturating_sub(WRITE_SIZE as u64);
            min_lower <= max_lower
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }

    let (speed_sum, speed_count) = all_active_speeds
        .iter()
        .copied()
        .filter(|&speed| speed > 0)
        .fold((0_u128, 0_u128), |(sum, count), speed| {
            (sum + u128::from(speed), count + 1)
        });
    let default_speed = speed_sum
        .checked_div(speed_count)
        .map(|avg| u64::try_from(avg.max(1)).unwrap_or(u64::MAX))
        .unwrap_or_else(|| stealing_speed_bps.filter(|&speed| speed > 0).unwrap_or(1));
    let effective_speed = |candidate: &SplitCandidate| -> u64 {
        match candidate.speed_bps {
            Some(speed) => speed.max(1),
            None => default_speed.max(1),
        }
    };

    // Select donor with maximum exact ETA = remaining / effective_speed using u128 cross-multiplication.
    let donor = eligible.into_iter().max_by(|a, b| {
        let rem_a = a.end - a.cursor;
        let rem_b = b.end - b.cursor;
        let spd_a = effective_speed(a);
        let spd_b = effective_speed(b);
        let lhs = u128::from(rem_a) * u128::from(spd_b);
        let rhs = u128::from(rem_b) * u128::from(spd_a);
        lhs.cmp(&rhs)
            .then_with(|| rem_a.cmp(&rem_b))
            .then_with(|| b.index.cmp(&a.index))
    })?;

    let remaining = donor.end - donor.cursor;
    let existing_speed = effective_speed(donor);
    let stealing_speed = stealing_speed_bps
        .filter(|&speed| speed > 0)
        .unwrap_or(default_speed)
        .max(1);

    let total_speed = u128::from(existing_speed) + u128::from(stealing_speed);
    let raw_lower = (u128::from(remaining) * u128::from(existing_speed)) / total_speed;
    let min_lower = donor
        .reserved_end
        .saturating_sub(donor.cursor)
        .max(WRITE_SIZE as u64);
    let max_lower = remaining.saturating_sub(WRITE_SIZE as u64);
    if min_lower > max_lower {
        return None;
    }
    let lower_bytes = (raw_lower as u64).clamp(min_lower, max_lower);
    let split_point = donor.cursor + lower_bytes;
    Some(SplitDecision {
        donor_index: donor.index,
        split_point,
    })
}

struct Run<'a> {
    engine: &'a Inner,
    id: &'a str,
    source: Source,
    active_source: AsyncMutex<ActiveSource>,
    active_url: Mutex<Url>,
    has_refresh_seed: AtomicBool,
    source_index: usize,
    expected_mirror_size: Option<u64>,
    more_sources: bool,
    candidate_mirrors: Vec<Source>,
    mirror_pool: Arc<MirrorPool>,
    replay: Option<Replay>,
    http: Arc<Http>,
    limiter: Arc<Limiter>,
    queue_limiter: Arc<Limiter>,
    profile: Mutex<FetchProfile>,
    concurrency: Mutex<ConcurrencyState>,
    concurrency_changed: watch::Sender<()>,
    live_connections: watch::Receiver<u8>,
    has_written: AtomicBool,
    range_fallback_tried: AtomicBool,
}

struct ActiveSource {
    source: Source,
    refresh_seed: Option<Source>,
    attempted: HashSet<Url>,
    generation: u32,
}

struct ConcurrencyState {
    effective_max_workers: usize,
    active_workers: usize,
    retiring_workers: usize,
    retry_at: Option<Instant>,
    retired_on_congestion: bool,
    host: String,
}

struct Plan {
    part: PathBuf,
    total: Option<u64>,
    ranges: bool,
    conditional: bool,
    indices: Vec<u8>,
    response: Option<(Response, Vec<u8>)>,
}

enum SegmentOutcome {
    Complete,
    Retired,
    Rebalance,
}

#[derive(Clone)]
struct Stop {
    transfer: watch::Receiver<bool>,
    group: watch::Receiver<bool>,
}

impl Stop {
    fn check(&self) -> Result<()> {
        if *self.transfer.borrow() || *self.group.borrow() {
            return Err(EngineError::Interrupted);
        }
        Ok(())
    }

    async fn during<T>(&mut self, future: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            biased;
            _ = self.transfer.wait_for(|requested| *requested) => Err(EngineError::Interrupted),
            _ = self.group.wait_for(|requested| *requested) => Err(EngineError::Interrupted),
            result = future => result,
        }
    }

    async fn wait(&mut self, delay: Duration) -> Result<()> {
        self.during(async {
            tokio::time::sleep(delay).await;
            Ok(())
        })
        .await
    }
}

impl Inner {
    pub(crate) async fn download(
        &self,
        id: &str,
        signal: watch::Receiver<bool>,
        live_connections: watch::Receiver<u8>,
    ) -> Result<OwnedMutexGuard<()>> {
        let (_probe_stop, probe_signal) = watch::channel(false);
        let mut stop = Stop {
            transfer: signal,
            group: probe_signal,
        };
        stop.check()?;
        let (record, segments, limiter, queue_limiter) = {
            let state = self.lock();
            let job = state.job(id)?;
            (
                job.record.clone(),
                job.segments.clone(),
                Arc::clone(&job.limiter),
                Arc::clone(&state.queue_limiters[&job.record.queue_id]),
            )
        };
        if record.request_fields_unavailable {
            return Err(EngineError::InvalidState(
                crate::storage::REFRESH_REQUEST_DETAILS,
            ));
        }
        let mut primary = Source::new(
            &record.source_url,
            &record.headers,
            record.referrer.as_deref(),
            self.config.allow_loopback,
        )?;
        let replay = browser_replay::prepare(&record, &mut primary, self.config.allow_loopback)?;
        let http = Arc::clone(&self.http.read().unwrap());
        let authorization = self.site_authorization.read().unwrap().clone();
        let mut result = Err(EngineError::InvalidState("download has no source"));
        for (index, mirror) in std::iter::once(None)
            .chain(record.mirror_urls.iter().map(Some))
            .enumerate()
        {
            stop.check()?;
            let mut source = match mirror {
                Some(url) => primary.for_isolated_mirror(url, self.config.allow_loopback)?,
                None => primary.clone(),
            };
            apply_site_authorization(&mut source, authorization.as_ref());
            let mut candidate_mirrors = Vec::new();
            for candidate_url in record.mirror_urls.iter().skip(index) {
                if let Ok(mut candidate) =
                    primary.for_isolated_mirror(candidate_url, self.config.allow_loopback)
                {
                    if candidate.url != source.url {
                        apply_site_authorization(&mut candidate, authorization.as_ref());
                        candidate_mirrors.push(candidate);
                    }
                }
            }
            let initial_workers = worker_cap(self, &http, &source.url, record.max_connections);
            let refresh_seed = if index == 0 {
                record
                    .origin_page_url
                    .as_deref()
                    .map(|url| source.for_mirror(url, self.config.allow_loopback))
                    .transpose()?
                    .or_else(|| {
                        sites::itchio::derive_refresh_seed_url(
                            &source.url,
                            record.referrer.as_deref(),
                            self.config.allow_loopback,
                        )
                        .and_then(|url| {
                            source
                                .for_mirror(url.as_str(), self.config.allow_loopback)
                                .ok()
                        })
                    })
                    .or_else(|| {
                        (record.resolved_page || sites::known_site(&source)).then(|| source.clone())
                    })
            } else {
                sites::known_site(&source).then(|| source.clone())
            };
            let mirror_pool = Arc::new(MirrorPool::new(source.clone(), record.validators.clone()));
            let initial_host = source.url.host_str().unwrap_or_default().to_owned();
            let has_refresh_seed = refresh_seed.is_some();
            let run = Run {
                engine: self,
                id,
                active_url: Mutex::new(source.url.clone()),
                has_refresh_seed: AtomicBool::new(has_refresh_seed),
                active_source: AsyncMutex::new(ActiveSource {
                    source: source.clone(),
                    refresh_seed,
                    attempted: HashSet::new(),
                    generation: 0,
                }),
                source,
                source_index: index,
                expected_mirror_size: mirror.and(record.expected_size_bytes),
                more_sources: index < record.mirror_urls.len(),
                candidate_mirrors,
                mirror_pool,
                replay: if index == 0 { replay.clone() } else { None },
                http: Arc::clone(&http),
                limiter: Arc::clone(&limiter),
                queue_limiter: Arc::clone(&queue_limiter),
                profile: Mutex::new(FetchProfile::default()),
                concurrency: Mutex::new(ConcurrencyState {
                    effective_max_workers: initial_workers,
                    active_workers: 0,
                    retiring_workers: 0,
                    retry_at: None,
                    retired_on_congestion: false,
                    host: initial_host,
                }),
                concurrency_changed: watch::channel(()).0,
                live_connections: live_connections.clone(),
                has_written: AtomicBool::new(false),
                range_fallback_tried: AtomicBool::new(false),
            };
            let resume = if index == 0 {
                run.resume_plan(&record, &segments).await?
            } else {
                None
            };
            let resumed = resume.is_some();
            if resumed && (record.resolved_page || sites::known_site(&run.source)) {
                let resolved = run.probe(&mut stop, ProbeMode::HeadThenRange).await?;
                run.set_active_url(resolved.source.url.clone());
                run.active_source.lock().await.source = resolved.source;
            }
            result = run.download(&mut stop, resume).await;
            if resumed
                || run.has_written.load(Ordering::Relaxed)
                || !result.as_ref().is_err_and(|error| {
                    error.is_transient()
                        || matches!(
                            error,
                            EngineError::Status {
                                status: StatusCode::NOT_FOUND | StatusCode::FORBIDDEN,
                                ..
                            } | EngineError::InvalidResponse(
                                "mirror size differs from expected size"
                            )
                        )
                })
            {
                break;
            }
        }
        result
    }
}

impl Run<'_> {
    fn active_url(&self) -> Url {
        self.active_url.lock().unwrap().clone()
    }

    fn set_active_url(&self, url: Url) {
        *self.active_url.lock().unwrap() = url;
    }

    async fn download(&self, stop: &mut Stop, resume: Option<Plan>) -> Result<OwnedMutexGuard<()>> {
        let mut plan = match resume {
            Some(plan) => plan,
            None => self.fresh_plan(stop, ProbeMode::HeadThenRange).await?,
        };
        for restarts in 0..=RESTARTS {
            let status = self.execute_plan(&mut plan, stop).await;
            if self.keep_requested() {
                return self.finalize_kept_stream(&plan).await;
            }
            match status {
                Ok(None) => {
                    let result = self.finalize(stop).await;
                    if matches!(result, Err(EngineError::Interrupted)) && self.keep_requested() {
                        return self.finalize_kept_stream(&plan).await;
                    }
                    return result;
                }
                Ok(Some(reason)) if restarts < RESTARTS => {
                    let mode = if reason == RestartReason::RangeUnsupported || !plan.ranges {
                        ProbeMode::Full
                    } else {
                        ProbeMode::Range
                    };
                    plan = self.fresh_plan(stop, mode).await?;
                }
                Ok(Some(_)) => return Err(EngineError::RestartRequired),
                Err(error) => return Err(error),
            }
        }
        unreachable!("download loop returns after its final attempt")
    }

    async fn resume_plan(&self, record: &Record, segments: &Segments) -> Result<Option<Plan>> {
        let has_progress = segments
            .values()
            .any(|segment| segment.cursor > segment.start);
        let Some(total) = record.total else {
            return Ok(None);
        };
        if record.representation_source != self.source_index
            || !record.ranges
            || !has_progress
            || record.validators.if_range().is_none()
        {
            return Ok(None);
        }
        let (part, _) = record.paths()?;
        let path = part.clone();
        let length =
            tokio::task::spawn_blocking(move || output::regular_file_length(&path)).await??;
        if length != Some(total) {
            return Ok(None);
        }
        let mut segments = segments.clone();
        let mut file = File::open(&part).await?;
        if !verify_resume_extents(&mut file, &mut segments, total).await? {
            return Ok(None);
        }
        if !segments
            .values()
            .any(|segment| segment.cursor > segment.start)
        {
            return Ok(None);
        }
        let downloaded: u64 = segments
            .values()
            .map(|segment| segment.cursor.saturating_sub(segment.start))
            .sum();
        let remaining = output::additional_bytes_needed(total, downloaded, length, cfg!(windows));
        if remaining > 0 {
            self.engine
                .check_disk_space_for_transfer(Some(self.id), &record.save_dir, remaining)
                .await?;
        }
        {
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            db.replace_segments(&job.record, &segments)?;
            job.segments = segments.clone();
        }
        Ok(Some(Plan {
            part,
            total: record.total,
            ranges: true,
            conditional: true,
            indices: segments
                .values()
                .filter(|segment| segment.end != Some(segment.cursor))
                .map(|segment| segment.index)
                .collect(),
            response: None,
        }))
    }

    async fn fetch<T, F: Future<Output = Result<T>>>(
        &self,
        source: &Source,
        probing: bool,
        mut request: impl FnMut(FetchProfile) -> F,
    ) -> Result<T> {
        let initial = *self.profile.lock().unwrap();
        let mut profile = initial;
        let mut result = request(profile).await;
        let mut ipv4_exhausted = false;
        if result
            .as_ref()
            .is_err_and(|error| profile.ipv4_unavailable(error))
        {
            ipv4_exhausted = true;
            profile.ipv4_only = false;
            result = request(profile).await;
        }
        if let Err(error) = &result {
            if profile.should_fallback_http1(error)
                && (probing
                    || (!self.has_written.load(Ordering::Relaxed) && self.active_workers() <= 1))
            {
                let mut h1_profile = profile;
                h1_profile.http1_only = true;
                let attempted = request(h1_profile).await;
                if attempted.is_ok() || matches!(attempted, Err(EngineError::Status { .. })) {
                    profile = h1_profile;
                }
                result = attempted;
            }
        }
        while let Err(EngineError::Status {
            status: StatusCode::FORBIDDEN,
            sent_cookie,
            ..
        }) = &result
        {
            // A parallel rejection first reduces concurrency. Only a single worker
            // opening the representation can change its request profile.
            if !probing && (self.has_written.load(Ordering::Relaxed) || self.active_workers() > 1) {
                break;
            }
            let Some(next) = profile.fallback(source, *sent_cookie, ipv4_exhausted) else {
                break;
            };
            let mut attempted_profile = next;
            attempted_profile.single_connection_mode = true;
            let attempted = request(attempted_profile).await;
            if attempted
                .as_ref()
                .is_err_and(|error| next.ipv4_unavailable(error))
            {
                // Keep the 403 that triggered fallback and try header changes on any family.
                ipv4_exhausted = true;
                profile.ipv4_only = false;
                continue;
            }
            profile = next;
            result = attempted;
        }
        if result.is_ok() && profile != initial {
            let mut winning = self.profile.lock().unwrap();
            if *winning == initial {
                *winning = profile;
            }
        }
        result
    }

    fn active_workers(&self) -> usize {
        self.concurrency.lock().unwrap().active_workers
    }

    async fn get(
        &self,
        range: Option<(u64, u64)>,
        total: Option<u64>,
        validators: &Validators,
        conditional: bool,
    ) -> Result<GetOutcome> {
        loop {
            let (source, generation) = {
                let current = self.active_source.lock().await;
                (current.source.clone(), current.generation)
            };
            let result = self
                .fetch(&source, false, |profile| {
                    self.http.get_or_restart(
                        &source,
                        profile,
                        range,
                        total,
                        validators,
                        conditional || (range.is_some() && generation > 0),
                    )
                })
                .await;
            if !matches!(
                result,
                Err(EngineError::Status {
                    status: StatusCode::FORBIDDEN | StatusCode::GONE,
                    ..
                })
            ) {
                return result;
            }
            let mut active = self.active_source.lock().await;
            if generation != active.generation {
                continue;
            }
            let Some(seed) = active.refresh_seed.clone() else {
                if sites::itchio::is_expired_cdn_url(&source.url) {
                    return Err(sites::SiteRefusal::ItchLinkExpired.into());
                }
                return result;
            };
            if active.attempted.len() >= MAX_LINK_REFRESHES
                || active.attempted.contains(&source.url)
            {
                return result;
            }
            let refreshed = self
                .fetch(&seed, true, |profile| {
                    sites::probe(&self.http, &seed, profile, ProbeMode::HeadThenRange)
                })
                .await;
            if !matches!(&refreshed, Err(error) if error.is_transient()) {
                active.attempted.insert(source.url.clone());
            }
            let refreshed = refreshed?;
            let mut fresh_source = refreshed.source;
            if fresh_source.url == seed.url && refreshed.metadata.url != seed.url {
                fresh_source = match refreshed.metadata.response {
                    Some(response) => fresh_source.follow_page(
                        &response,
                        &refreshed.metadata.url,
                        self.http.allow_loopback,
                    )?,
                    None => fresh_source
                        .for_mirror(refreshed.metadata.url.as_str(), self.http.allow_loopback)?,
                };
            }
            if !refreshed.resolved && fresh_source.url == seed.url {
                return result;
            }
            self.set_active_url(fresh_source.url.clone());
            active.source = fresh_source;
            active.generation += 1;
        }
    }

    async fn get_from_mirror(
        &self,
        lease: &MirrorLease<'_>,
        range: Option<(u64, u64)>,
        total: Option<u64>,
        conditional: bool,
    ) -> Result<GetOutcome> {
        let use_conditional = conditional && lease.validators.if_range().is_some();
        self.fetch(&lease.source, false, |profile| {
            self.http.get_or_restart(
                &lease.source,
                profile,
                range,
                total,
                &lease.validators,
                use_conditional,
            )
        })
        .await
    }

    async fn populate_mirror_pool(&self, stop: &mut Stop, plan: &Plan) -> Result<()> {
        let Some(total) = plan.total.filter(|&total| total > 0 && plan.ranges) else {
            return Ok(());
        };
        let primary_source = self.active_source.lock().await.source.clone();
        let primary_validators = self.validators()?;
        self.mirror_pool
            .update_primary(primary_source.clone(), primary_validators.clone());
        if self.candidate_mirrors.is_empty() {
            return Ok(());
        }
        let profile = *self.profile.lock().unwrap();
        let mut primary_sample = None;
        for candidate in &self.candidate_mirrors {
            stop.check()?;
            let (_outcome, verified) = stop
                .during(async {
                    Ok(mirrors::verify_mirror_candidate(
                        &self.http,
                        &primary_source,
                        &primary_validators,
                        &mut primary_sample,
                        candidate,
                        profile,
                        total,
                    )
                    .await)
                })
                .await?;
            if let Some(verified) = verified {
                self.mirror_pool.add_verified(verified);
            }
        }
        Ok(())
    }

    async fn wait_for_server(&self, stop: &mut Stop, target_host: Option<&str>) -> Result<()> {
        loop {
            let (local_deadline, primary_host) = {
                let concurrency = self.concurrency.lock().unwrap();
                (concurrency.retry_at, concurrency.host.clone())
            };
            let effective_host = target_host.unwrap_or(&primary_host);
            let matches_primary =
                crate::hosts::host_key(effective_host) == crate::hosts::host_key(&primary_host);
            let local_delay = if matches_primary {
                local_deadline.and_then(|time| time.checked_duration_since(Instant::now()))
            } else {
                None
            };
            let host_delay = self.http.backoff.remaining(effective_host);
            let delay = match (local_delay, host_delay) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let Some(delay) = delay else {
                return Ok(());
            };
            stop.wait(delay).await?;
        }
    }

    async fn probe(&self, stop: &mut Stop, mode: ProbeMode) -> Result<ResolvedProbe> {
        let initial_url = self.active_url();
        self.wait_for_server(stop, initial_url.host_str()).await?;
        let source = self.active_source.lock().await.source.clone();
        if let Some(replay) = &self.replay {
            let form = if replay.requires_form() {
                self.lock_browser_form()
            } else {
                None
            };
            return stop.during(replay.probe(&self.http, &source, form)).await;
        }
        for retry in 0..=RETRIES {
            let current_source = self.active_source.lock().await.source.clone();
            let response = stop
                .during(self.fetch(&current_source, true, |profile| {
                    sites::probe(&self.http, &current_source, profile, mode)
                }))
                .await;
            if let Err(EngineError::Status {
                status: StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE,
                retry_after,
                host,
                ..
            }) = &response
            {
                self.http.backoff.record_busy(host, *retry_after);
                let mut concurrency = self.concurrency.lock().unwrap();
                concurrency.effective_max_workers = (concurrency.effective_max_workers / 2).max(1);
                self.engine
                    .host_limits
                    .back_off(host, concurrency.effective_max_workers);
            }
            if matches!(
                response,
                Err(EngineError::Status {
                    status: StatusCode::FORBIDDEN | StatusCode::GONE,
                    ..
                })
            ) {
                let maybe_seed = {
                    let mut active = self.active_source.lock().await;
                    let can_refresh = active
                        .refresh_seed
                        .as_ref()
                        .is_some_and(|seed| seed.url != current_source.url)
                        && active.attempted.len() < MAX_LINK_REFRESHES
                        && !active.attempted.contains(&current_source.url);
                    if can_refresh {
                        active.attempted.insert(current_source.url.clone());
                        active.refresh_seed.clone()
                    } else {
                        None
                    }
                };
                if let Some(seed) = maybe_seed {
                    let refreshed = stop
                        .during(self.fetch(&seed, true, |profile| {
                            sites::probe(&self.http, &seed, profile, mode)
                        }))
                        .await?;
                    let mut active = self.active_source.lock().await;
                    self.set_active_url(refreshed.source.url.clone());
                    active.source = refreshed.source.clone();
                    active.generation += 1;
                    return Ok(refreshed);
                } else if sites::itchio::is_expired_cdn_url(&current_source.url) {
                    return Err(sites::SiteRefusal::ItchLinkExpired.into());
                }
            }
            match response {
                Err(error) if error.is_transient() && retry < RETRIES && !self.more_sources => {
                    stop.wait(retry_delay(retry, true, &error)).await?
                }
                response => return response,
            }
        }
        unreachable!("probe loop returns after its final attempt")
    }

    fn lock_browser_form(&self) -> Option<String> {
        self.engine
            .lock()
            .jobs
            .get_mut(self.id)?
            .record
            .browser
            .form_body
            .take()
    }

    async fn fresh_plan(&self, stop: &mut Stop, mode: ProbeMode) -> Result<Plan> {
        let ResolvedProbe {
            metadata: meta,
            source,
            prefix,
            resolved,
        } = self.probe(stop, mode).await?;
        if self
            .expected_mirror_size
            .is_some_and(|size| meta.total != Some(size))
        {
            return Err(EngineError::InvalidResponse(
                "mirror size differs from expected size",
            ));
        }
        if mode == ProbeMode::Full
            && !meta
                .response
                .as_ref()
                .is_some_and(|response| response.status().is_success())
        {
            return Err(EngineError::InvalidResponse(
                "full probe did not return a successful GET",
            ));
        }
        stop.check()?;
        if let Some(total) = meta.total.filter(|&bytes| bytes > 0) {
            let (save_dir, part_path) = {
                let state = self.engine.lock();
                let record = &state.job(self.id)?.record;
                (
                    record.save_dir.clone(),
                    record.paths().map(|(part, _)| part).ok(),
                )
            };
            let part_len = if let Some(path) = part_path {
                tokio::task::spawn_blocking(move || output::regular_file_length(&path)).await??
            } else {
                None
            };
            let needed = output::additional_bytes_needed(total, 0, part_len, cfg!(windows));
            if needed > 0 {
                self.engine
                    .check_disk_space_for_transfer(Some(self.id), &save_dir, needed)
                    .await?;
            }
        }
        {
            let mut active = self.active_source.lock().await;
            self.set_active_url(source.url.clone());
            active.source = source;
            if resolved && active.refresh_seed.is_none() {
                active.refresh_seed = Some(self.source.clone());
                self.has_refresh_seed.store(true, Ordering::Relaxed);
            }
        }
        let configured = self.engine.lock().job(self.id)?.record.max_connections;
        let cap = worker_cap(self.engine, &self.http, &meta.url, configured);
        {
            let mut concurrency = self.concurrency.lock().unwrap();
            concurrency.effective_max_workers = concurrency.effective_max_workers.min(cap);
            concurrency.host = meta.url.host_str().unwrap_or_default().into();
        }
        self.has_written.store(false, Ordering::Relaxed);
        let plan = {
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            let mut record = job.record.clone();
            if let Some(filename) = meta.filename.filter(|_| record.use_server_filename) {
                record.filename = filename;
                record.use_server_filename = false;
            }
            let reprobe = record.status != TransferStatus::Probing;
            record.set_status(TransferStatus::Probing);
            record.representation_source = self.source_index;
            record.resolved_page = record.resolved_page || resolved;
            record.total = meta.total;
            record.ranges = meta.ranges && meta.total.is_some();
            record.validators = meta.validators;
            record.protocol = meta.protocol.into();
            record.sha256_verified = None;
            record.commit_digest = None;
            let (part, _) = record.paths()?;
            let segments = partition(record.total, record.ranges, record.max_connections);
            let indices = segments
                .values()
                .filter(|s| s.state != SegmentState::Completed)
                .map(|s| s.index)
                .collect();
            let destroys_progress = job
                .segments
                .values()
                .any(|segment| segment.cursor > segment.start);
            // Clear progress in SQLite before performing the destructive reset.
            db.replace_segments(&record, &segments)?;
            let plan = Plan {
                part,
                total: record.total,
                ranges: record.ranges,
                conditional: false,
                indices,
                response: meta.response.map(|response| (response, prefix)),
            };
            job.record = record;
            job.segments = segments;
            job.connect_rtt_ms = meta.connect_rtt_ms.or(job.connect_rtt_ms);
            job.connection = meta.connection.or(job.connection);
            if destroys_progress {
                db.checkpoint(false)?;
            }
            if reprobe {
                self.engine.status(self.id, TransferStatus::Probing);
            }
            plan
        };
        let part = plan.part.clone();
        let total = plan.total;
        tokio::task::spawn_blocking(move || output::reset_part(&part, total)).await??;
        Ok(plan)
    }

    async fn execute_plan(
        &self,
        plan: &mut Plan,
        stop: &mut Stop,
    ) -> Result<Option<RestartReason>> {
        stop.check()?;
        self.populate_mirror_pool(stop, plan).await?;
        let mut live_connections = self.live_connections.clone();
        let requested_connections = *live_connections.borrow_and_update();
        let mut previous_requested = requested_connections;
        let active_url = self.active_url();
        let live_cap = worker_cap(self.engine, &self.http, &active_url, requested_connections);
        let (effective_max_workers, worker_count) = {
            let mut concurrency = self.concurrency.lock().unwrap();
            concurrency.effective_max_workers = concurrency.effective_max_workers.min(live_cap);
            let worker_count = plan.indices.len().min(concurrency.effective_max_workers);
            concurrency.active_workers = worker_count;
            concurrency.retiring_workers = 0;
            concurrency.retired_on_congestion = false;
            (concurrency.effective_max_workers, worker_count)
        };
        let mut active_indices = plan.indices[..worker_count].to_vec();
        self.activate(&active_indices)?;
        if plan.indices.is_empty() {
            if plan.conditional && plan.total.is_some_and(|total| total > 0) {
                // A paused transfer can already have all its bytes on disk.
                // Verify its old representation before publishing the part file.
                let validators = self.validators()?;
                for retry in 0..=RETRIES {
                    match stop
                        .during(self.get(Some((0, 0)), plan.total, &validators, true))
                        .await
                    {
                        Err(error) if error.is_transient() && retry < RETRIES => {
                            stop.wait(retry_delay(retry, true, &error)).await?;
                        }
                        Ok(GetOutcome::Response(_)) => break,
                        Ok(GetOutcome::Restart(reason)) => return Ok(Some(reason)),
                        Err(error) => return Err(error),
                    }
                }
            }
            return Ok(None);
        }
        if plan.ranges && active_indices.len() < effective_max_workers {
            let extra = effective_max_workers - active_indices.len();
            for _ in 0..extra {
                let Some(next_index) = self.claim_or_split_for_new_worker(true)? else {
                    break;
                };
                active_indices.push(next_index);
                let mut concurrency = self.concurrency.lock().unwrap();
                concurrency.active_workers += 1;
            }
        }
        let mut response = plan.response.take();
        let restart = Mutex::new(None);
        let (group_stop, group) = watch::channel(false);
        let mut workers = FuturesUnordered::new();
        for (worker_index, &index) in active_indices.iter().enumerate() {
            let stagger = if self.engine.config.allow_loopback {
                Duration::ZERO
            } else {
                Duration::from_millis(25 * worker_index as u64)
            };
            workers.push(self.worker(
                plan,
                index,
                &restart,
                Stop {
                    transfer: stop.transfer.clone(),
                    group: group.clone(),
                },
                response.take(),
                stagger,
            ));
        }
        let mut failure = None;
        let mut connections_open = true;
        while !workers.is_empty() {
            tokio::select! {
                Some(result) = workers.next() => {
                    let retired = matches!(result, Ok(true));
                    {
                        let mut concurrency = self.concurrency.lock().unwrap();
                        concurrency.active_workers = concurrency.active_workers.saturating_sub(1);
                        if retired {
                            concurrency.retiring_workers = concurrency.retiring_workers.saturating_sub(1);
                        }
                    }
                    if let Err(error) = result {
                        if failure.is_none()
                            || (matches!(failure, Some(EngineError::Interrupted))
                                && !matches!(error, EngineError::Interrupted))
                        {
                            failure = Some(error);
                        }
                        group_stop.send_replace(true);
                    }
                }
                changed = live_connections.changed(), if connections_open && failure.is_none() => {
                    if changed.is_err() {
                        connections_open = false;
                        continue;
                    }
                    let requested = *live_connections.borrow_and_update();
                    let increased = requested > previous_requested;
                    previous_requested = requested;
                    let active_url = self.active_url();
                    let new_cap = worker_cap(self.engine, &self.http, &active_url, requested);
                    let spawn_count = {
                        let mut concurrency = self.concurrency.lock().unwrap();
                        let target_cap = if increased {
                            new_cap
                        } else {
                            concurrency.effective_max_workers.min(new_cap)
                        };
                        concurrency.effective_max_workers = target_cap;
                        let live = concurrency
                            .active_workers
                            .saturating_sub(concurrency.retiring_workers);
                        if plan.ranges && target_cap > live {
                            target_cap - live
                        } else {
                            0
                        }
                    };
                    if spawn_count > 0 {
                        for _ in 0..spawn_count {
                            let Some(next_index) = self.claim_or_split_for_new_worker(plan.ranges)? else {
                                break;
                            };
                            {
                                let mut concurrency = self.concurrency.lock().unwrap();
                                concurrency.active_workers += 1;
                            }
                            workers.push(self.worker(
                                plan,
                                next_index,
                                &restart,
                                Stop {
                                    transfer: stop.transfer.clone(),
                                    group: group.clone(),
                                },
                                None,
                                Duration::ZERO,
                            ));
                        }
                    } else {
                        self.concurrency_changed.send_replace(());
                    }
                }
            }
        }
        if matches!(failure, Some(EngineError::RestartRequired)) {
            let reason = (*restart.lock().unwrap()).unwrap_or(RestartReason::RepresentationChanged);
            return Ok(Some(reason));
        }
        if let Some(error) = failure {
            return Err(error);
        }
        let all_complete = self
            .engine
            .lock()
            .job(self.id)?
            .segments
            .values()
            .all(|segment| {
                segment.state == SegmentState::Completed && segment.end == Some(segment.cursor)
            });
        if !all_complete {
            return Err(EngineError::InvalidState(
                "transfer stopped before all segments completed",
            ));
        }
        Ok(None)
    }

    fn activate(&self, indices: &[u8]) -> Result<()> {
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        let mut record = job.record.clone();
        let mut segments = job.segments.clone();
        record.set_status(TransferStatus::Active);
        for segment in segments.values_mut() {
            segment.state = if segment.end == Some(segment.cursor) {
                SegmentState::Completed
            } else {
                SegmentState::Pending
            };
            segment.reset_speed_tracking();
        }
        for index in indices {
            let segment = segments.get_mut(index).unwrap();
            segment.state = SegmentState::Active;
        }
        db.replace_segments(&record, &segments)?;
        job.record = record;
        job.segments = segments;
        self.engine.status(self.id, TransferStatus::Active);
        Ok(())
    }

    async fn worker(
        &self,
        plan: &Plan,
        mut index: u8,
        restart: &Mutex<Option<RestartReason>>,
        mut stop: Stop,
        mut response: Option<(Response, Vec<u8>)>,
        stagger: Duration,
    ) -> Result<bool> {
        if !stagger.is_zero() {
            stop.wait(stagger).await?;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&plan.part)
            .await?;
        loop {
            stop.check()?;
            let outcome = self
                .download_segment(plan, index, &mut file, restart, &mut stop, response.take())
                .await?;
            let (next_index, retired) = match outcome {
                SegmentOutcome::Complete => {
                    stop.check()?;
                    self.finish_segment(index, plan.ranges)?
                }
                SegmentOutcome::Rebalance => {
                    stop.check()?;
                    self.reassign_segment(index)?
                }
                SegmentOutcome::Retired => return Ok(true),
            };
            if retired {
                return Ok(true);
            }
            let Some(next_index) = next_index else {
                return Ok(false);
            };
            index = next_index;
        }
    }

    async fn download_segment(
        &self,
        plan: &Plan,
        index: u8,
        file: &mut File,
        restart: &Mutex<Option<RestartReason>>,
        stop: &mut Stop,
        mut probe_response: Option<(Response, Vec<u8>)>,
    ) -> Result<SegmentOutcome> {
        let mut retry = 0_u32;
        let mut mirror_failovers = 0_usize;
        let mut last_failed_mirror = None;
        loop {
            stop.check()?;
            let (range, total, validators, conditional, untouched) = {
                let state = self.engine.lock();
                let job = state.job(self.id)?;
                let segment = &job.segments[&index];
                if plan.ranges && segment.end == Some(segment.cursor) {
                    return Ok(SegmentOutcome::Complete);
                }
                let range = plan
                    .ranges
                    .then(|| (segment.cursor, segment.end.unwrap() - 1));
                let whole_transfer_untouched = !self.has_written.load(Ordering::Relaxed)
                    && job.segments.values().all(|item| item.cursor == item.start);
                (
                    range,
                    job.record.total,
                    job.record.validators.clone(),
                    plan.conditional || segment.cursor > segment.start,
                    whole_transfer_untouched,
                )
            };
            let lease = (plan.ranges && probe_response.is_none())
                .then(|| self.mirror_pool.acquire(last_failed_mirror));
            let using_mirror = lease.as_ref().is_some_and(|lease| !lease.is_primary);
            let lease_index = lease.as_ref().map_or(0, |lease| lease.index);
            let result = async {
                let (outcome, prefix) = if let Some((response, prefix)) = probe_response
                    .take()
                    .filter(|_| index == 0 && range.is_none() && untouched)
                {
                    (GetOutcome::Response(response), prefix)
                } else {
                    let target_host = if let Some(lease) =
                        lease.as_ref().filter(|lease| !lease.is_primary)
                    {
                        lease.source.url.host_str().map(str::to_owned)
                    } else {
                        self.active_url().host_str().map(str::to_owned)
                    };
                    self.wait_for_server(stop, target_host.as_deref()).await?;
                    let mut concurrency_changed = self.concurrency_changed.subscribe();
                    let allow_rebalance = !self.has_refresh_seed.load(Ordering::Relaxed);
                    let outcome = stop
                        .during(async {
                            tokio::select! {
                                biased;
                                result = async {
                                    if let Some(lease) = lease.as_ref().filter(|lease| !lease.is_primary) {
                                        self.get_from_mirror(lease, range, total, conditional).await
                                    } else {
                                        self.get(range, total, &validators, conditional).await
                                    }
                                } => result.map(Some),
                                _ = concurrency_changed.changed(), if allow_rebalance => Ok(None),
                            }
                        })
                        .await?;
                    let Some(outcome) = outcome else {
                        return Ok(SegmentOutcome::Rebalance);
                    };
                    (outcome, Vec::new())
                };
                let response = match outcome {
                    GetOutcome::Response(response) => response,
                    GetOutcome::Restart(reason) => {
                        if using_mirror {
                            return Err(EngineError::RestartRequired);
                        }
                        record_restart(restart, reason);
                        return Err(EngineError::RestartRequired);
                    }
                };
                if !using_mirror {
                    if let Err(error) = self.note_response(&response, conditional) {
                        if matches!(error, EngineError::RestartRequired) {
                            record_restart(restart, RestartReason::RepresentationChanged);
                        }
                        return Err(error);
                    }
                    if let Ok(updated) = self.validators() {
                        self.mirror_pool.update_validators(0, updated);
                    }
                }
                let coding = if plan.ranges {
                    ContentCoding::Identity
                } else {
                    ContentCoding::from_response(&response)?
                };
                if coding != ContentCoding::Identity && total.is_some() {
                    self.clear_stream_length(index, file).await?;
                }
                file.seek(SeekFrom::Start(range.map_or(0, |(start, _)| start)))
                    .await?;
                self.write_response(coding.reader(response, prefix), index, plan.ranges, file, stop)
                    .await
            }
            .await;
            let Err(error) = result else {
                if lease.is_some() {
                    self.mirror_pool.record_success(lease_index);
                }
                return result;
            };
            drop(lease);
            stop.check()?;
            let has_fallback = if using_mirror {
                self.mirror_pool.has_other_enabled(lease_index)
            } else {
                self.mirror_pool.has_other_healthy(lease_index)
            };
            let permanent_mirror_error = using_mirror
                && matches!(
                    error,
                    EngineError::RestartRequired
                        | EngineError::InvalidResponse(_)
                        | EngineError::BlockedAddress(_)
                        | EngineError::Status {
                            status: StatusCode::FORBIDDEN
                                | StatusCode::NOT_FOUND
                                | StatusCode::GONE
                                | StatusCode::PRECONDITION_FAILED,
                            ..
                        }
                );
            if plan.ranges
                && has_fallback
                && (permanent_mirror_error
                    || (mirror_failovers < 8 && (using_mirror || error.is_transient())))
            {
                self.mirror_pool
                    .record_failure(lease_index, permanent_mirror_error);
                last_failed_mirror = Some(lease_index);
                if !permanent_mirror_error {
                    mirror_failovers += 1;
                }
                continue;
            }
            if let EngineError::Status {
                status: StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE,
                retry_after,
                host,
                ..
            } = &error
            {
                self.http.backoff.record_busy(host, *retry_after);
            }
            if plan.ranges && self.retire_on_congestion(index, &error)? {
                return Ok(SegmentOutcome::Retired);
            }
            let (single_worker, can_replace_ranges, post_backdown_grace) = {
                let concurrency = self.concurrency.lock().unwrap();
                // Keep partial ranges resumable when congestion retired a worker.
                (
                    concurrency.active_workers <= concurrency.retiring_workers + 1,
                    untouched || !concurrency.retired_on_congestion,
                    concurrency.retired_on_congestion,
                )
            };
            if single_worker
                && plan.ranges
                && can_replace_ranges
                && matches!(
                    error,
                    EngineError::Status { status, .. }
                        if status.as_u16() >= 400
                            && !matches!(
                                status,
                                StatusCode::UNAUTHORIZED
                                    | StatusCode::NOT_FOUND
                                    | StatusCode::GONE
                                    | StatusCode::PRECONDITION_FAILED
                            )
                )
                && !self.range_fallback_tried.swap(true, Ordering::Relaxed)
            {
                stop.wait(retry_delay(retry, true, &error)).await?;
                record_restart(restart, RestartReason::RangeUnsupported);
                return Err(EngineError::RestartRequired);
            }
            let grace_retry = single_worker
                && post_backdown_grace
                && retry < 2
                && matches!(
                    error,
                    EngineError::Status { status, .. }
                        if matches!(
                            status,
                            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                        ) || matches!(status.as_u16(), 460..=499 | 509)
                );
            if (!error.is_transient() && !grace_retry) || retry == RETRIES {
                return Err(error);
            }
            stop.wait(retry_delay(retry, single_worker, &error)).await?;
            if !plan.ranges {
                self.reset_stream(index, file, stop).await?;
            }
            retry += 1;
        }
    }

    fn validators(&self) -> Result<Validators> {
        Ok(self.engine.lock().job(self.id)?.record.validators.clone())
    }

    fn note_response(&self, response: &Response, conditional: bool) -> Result<()> {
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        job.connect_rtt_ms = connect_rtt_ms(response).or(job.connect_rtt_ms);
        job.connection = observed_connection(response).or(job.connection);
        let mut record = job.record.clone();
        let known = &mut record.validators;
        if known.changed(response, conditional) {
            return Err(EngineError::RestartRequired);
        }
        let found = Validators::from_response(response);
        let protocol = protocol(response);
        if record.use_server_filename
            || (!known.etag_present && found.etag_present)
            || (known.etag.is_none() && found.etag.is_some())
            || (known.last_modified.is_none() && found.last_modified.is_some())
            || protocol != record.protocol
        {
            if !known.etag_present && found.etag_present {
                known.etag_present = true;
                known.etag = found.etag;
                known.etag_raw = found.etag_raw;
                if conditional && known.if_range().is_none() {
                    return Err(EngineError::RestartRequired);
                }
            } else {
                known.etag = known.etag.take().or(found.etag);
                known.etag_raw = known.etag_raw.take().or(found.etag_raw);
            }
            known.last_modified = known.last_modified.take().or(found.last_modified);
            record.protocol = protocol.into();
            if record.use_server_filename {
                if let Some(filename) = crate::http::filename(response) {
                    record.filename = filename;
                }
                record.use_server_filename = false;
            }
            db.save_record(&record)?;
            job.record = record;
        }
        Ok(())
    }

    fn retire_on_congestion(&self, index: u8, error: &EngineError) -> Result<bool> {
        if !is_parallel_backdown_error(error) {
            return Ok(false);
        }
        let (new_cap, connection_host) = {
            let mut concurrency = self.concurrency.lock().unwrap();
            if concurrency.active_workers <= concurrency.retiring_workers + 1 {
                if let EngineError::Status {
                    status: StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE,
                    host,
                    ..
                } = error
                {
                    self.engine
                        .host_limits
                        .back_off(host, concurrency.effective_max_workers / 2);
                }
                return Ok(false);
            }
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            if !has_active_peer(&job.segments, index) {
                return Ok(false);
            }
            let segment = pending_segment(&job.segments[&index]);
            let has_progress = segment.cursor > segment.start;
            db.edit_segments(self.id, &[&segment], None)?;
            job.segments.insert(index, segment);
            concurrency.retiring_workers += 1;
            concurrency.effective_max_workers = (concurrency.effective_max_workers / 2).max(1);
            concurrency.retired_on_congestion = true;
            let delay = error.retry_after();
            if !delay.is_zero() {
                concurrency.retry_at = concurrency.retry_at.max(Some(Instant::now() + delay));
            }
            if has_progress {
                // An interrupted range may need its original validator or refreshed URL.
                // Let workers waiting for response headers pick it up without dropping live bodies.
                self.concurrency_changed.send_replace(());
            }
            (concurrency.effective_max_workers, concurrency.host.clone())
        };
        if should_learn_host_cap(error) {
            if let EngineError::Status { host, .. } = error {
                self.engine.host_limits.back_off(host, new_cap);
            } else {
                self.engine.host_limits.back_off(&connection_host, new_cap);
            }
        }
        Ok(true)
    }

    fn try_retire_for_cap(&self, index: u8) -> bool {
        let mut concurrency = self.concurrency.lock().unwrap();
        let live = concurrency
            .active_workers
            .saturating_sub(concurrency.retiring_workers);
        if live > 1
            && live > concurrency.effective_max_workers
            && self
                .engine
                .lock()
                .job(self.id)
                .is_ok_and(|job| has_active_peer(&job.segments, index))
        {
            concurrency.retiring_workers += 1;
            true
        } else {
            false
        }
    }

    fn should_retire_for_cap(&self, index: u8) -> bool {
        let concurrency = self.concurrency.lock().unwrap();
        let live = concurrency
            .active_workers
            .saturating_sub(concurrency.retiring_workers);
        live > 1
            && live > concurrency.effective_max_workers
            && self
                .engine
                .lock()
                .job(self.id)
                .is_ok_and(|job| has_active_peer(&job.segments, index))
    }

    fn park_segment_for_cap(&self, index: u8) -> Result<bool> {
        let mut concurrency = self.concurrency.lock().unwrap();
        let live = concurrency
            .active_workers
            .saturating_sub(concurrency.retiring_workers);
        if live <= 1 || live <= concurrency.effective_max_workers {
            return Ok(false);
        }
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        if !has_active_peer(&job.segments, index) {
            return Ok(false);
        }
        let current = &job.segments[&index];
        if current.end == Some(current.cursor) {
            return Ok(false);
        }
        let pending = pending_segment(current);
        db.edit_segments(self.id, &[&pending], None)?;
        job.segments.insert(index, pending);
        concurrency.retiring_workers += 1;
        Ok(true)
    }

    fn claim_or_split_for_new_worker(&self, ranges: bool) -> Result<Option<u8>> {
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        if let Some(pending) = job.segments.values().find(|segment| {
            segment.state == SegmentState::Pending && segment.end != Some(segment.cursor)
        }) {
            let mut active = pending.clone();
            active.state = SegmentState::Active;
            active.reset_speed_tracking();
            let next_index = active.index;
            db.edit_segments(self.id, &[&active], None)?;
            job.segments.insert(next_index, active);
            return Ok(Some(next_index));
        }
        if !ranges {
            return Ok(None);
        }
        let candidates: Vec<SplitCandidate> = job
            .segments
            .values()
            .filter(|segment| segment.state == SegmentState::Active)
            .filter_map(|segment| {
                Some(SplitCandidate {
                    index: segment.index,
                    cursor: segment.cursor,
                    reserved_end: segment.reserved_end,
                    end: segment.end?,
                    speed_bps: segment.measured_speed(),
                })
            })
            .collect();
        let all_active_speeds: Vec<u64> = job
            .segments
            .values()
            .filter(|segment| segment.state == SegmentState::Active)
            .map(|segment| segment.speed)
            .collect();
        let Some(decision) = select_speed_weighted_split(&candidates, &all_active_speeds, None)
        else {
            return Ok(None);
        };
        let donor = &job.segments[&decision.donor_index];
        let mut lower = donor.clone();
        let split_point = decision.split_point;
        debug_assert!(lower.reserved_end <= split_point);
        let old_end = lower.end.replace(split_point);
        let (next_index, merge) = free_index(&job.segments)?;
        let upper = Segment::new(next_index, split_point, old_end, SegmentState::Active);
        let mut changed = vec![&lower, &upper];
        let removed = merge.as_ref().map(|(merged, removed)| {
            changed.push(merged);
            *removed
        });
        db.edit_segments(self.id, &changed, removed)?;
        if let Some((merged, removed)) = merge {
            job.segments.remove(&removed);
            job.segments.insert(merged.index, merged);
        }
        let lower_index = lower.index;
        job.segments.insert(lower_index, lower);
        job.segments.insert(next_index, upper);
        let _ = self.engine.events.send(EngineEvent::SegmentSplit {
            transfer_id: self.id.into(),
            lower_index,
            upper_index: next_index,
            split_point,
        });
        Ok(Some(next_index))
    }

    fn reassign_segment(&self, index: u8) -> Result<(Option<u8>, bool)> {
        let retire = self.try_retire_for_cap(index);
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        let current = pending_segment(&job.segments[&index]);
        if retire {
            db.edit_segments(self.id, &[&current], None)?;
            job.segments.insert(index, current);
            return Ok((None, true));
        }
        let Some(pending) = job.segments.values().find(|segment| {
            segment.state == SegmentState::Pending && segment.cursor > segment.start
        }) else {
            return Ok((Some(index), false));
        };
        let mut next = pending.clone();
        next.state = SegmentState::Active;
        next.reset_speed_tracking();
        let next_index = next.index;
        db.edit_segments(self.id, &[&current, &next], None)?;
        job.segments.insert(index, current);
        job.segments.insert(next_index, next);
        Ok((Some(next_index), false))
    }

    async fn reset_stream(&self, index: u8, file: &File, stop: &Stop) -> Result<()> {
        let total = {
            let mut state = self.engine.lock();
            stop.check()?;
            let (db, job) = state.job_mut(self.id)?;
            let segment = job.segments.get_mut(&index).unwrap();
            let reset = Segment::new(index, 0, segment.end, segment.state);
            db.save_cursor(self.id, &reset)?;
            *segment = reset;
            job.record.total
        };
        file.set_len(0).await?;
        file.set_len(total.unwrap_or(0)).await?;
        Ok(())
    }

    async fn clear_stream_length(&self, index: u8, file: &File) -> Result<()> {
        {
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            let mut record = job.record.clone();
            record.total = None;
            let mut segments = job.segments.clone();
            segments.get_mut(&index).unwrap().end = None;
            db.replace_segments(&record, &segments)?;
            job.record = record;
            job.segments = segments;
        }
        file.set_len(0).await?;
        Ok(())
    }

    async fn write_response(
        &self,
        reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
        index: u8,
        ranges: bool,
        file: &mut File,
        stop: &mut Stop,
    ) -> Result<SegmentOutcome> {
        let outcome = self
            .stream_response(reader, index, ranges, file, stop)
            .await;
        if !matches!(outcome, Ok(SegmentOutcome::Retired)) {
            self.checkpoint_segment(index, file, true).await?;
        }
        outcome
    }

    async fn stream_response(
        &self,
        mut reader: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
        index: u8,
        ranges: bool,
        file: &mut File,
        stop: &mut Stop,
    ) -> Result<SegmentOutcome> {
        let mut buffer = [0; WRITE_SIZE];
        let mut sample_after = Instant::now() + 2 * SLOW_SAMPLE;
        let mut slow_samples = 0;
        let mut concurrency_changed = self.concurrency_changed.subscribe();
        loop {
            if ranges && self.remaining(index, 1)? == 0 {
                return Ok(SegmentOutcome::Complete);
            }
            if ranges && self.should_retire_for_cap(index) {
                self.checkpoint_segment(index, file, true).await?;
                if self.park_segment_for_cap(index)? {
                    return Ok(SegmentOutcome::Retired);
                }
            }
            let count = stop
                .during(async {
                    let read = reader.read(&mut buffer);
                    tokio::pin!(read);
                    if !ranges {
                        return Ok(Some(read.await?));
                    }
                    loop {
                        if Instant::now() >= sample_after {
                            sample_after = Instant::now() + SLOW_SAMPLE;
                            if self.is_slow_segment(index)? {
                                slow_samples += 1;
                                if slow_samples >= 2 {
                                    self.checkpoint_segment(index, file, true).await?;
                                    if self.park_slow_segment(index)? {
                                        return Ok(None);
                                    }
                                }
                            } else {
                                slow_samples = 0;
                            }
                        }
                        tokio::select! {
                            result = &mut read => return Ok(Some(result?)),
                            _ = tokio::time::sleep_until(sample_after) => {}
                            Ok(()) = concurrency_changed.changed() => {
                                if self.should_retire_for_cap(index) {
                                    self.checkpoint_segment(index, file, true).await?;
                                    if self.park_segment_for_cap(index)? {
                                        return Ok(None);
                                    }
                                }
                            }
                        }
                    }
                })
                .await?;
            let Some(count) = count else {
                return Ok(SegmentOutcome::Retired);
            };
            if count == 0 {
                let state = self.engine.lock();
                let segment = &state.job(self.id)?.segments[&index];
                if segment.end.is_some_and(|end| segment.cursor < end) {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "incomplete HTTP body",
                    )
                    .into());
                }
                return Ok(SegmentOutcome::Complete);
            }
            let chunk = &buffer[..count];
            let mut offset = 0;
            while offset < chunk.len() {
                let available = self.remaining(index, (chunk.len() - offset).min(WRITE_SIZE))?;
                if available == 0 {
                    return if ranges {
                        Ok(SegmentOutcome::Complete)
                    } else {
                        Err(EngineError::RestartRequired)
                    };
                }
                stop.during(async {
                    self.engine
                        .global_limiter
                        .acquire(&self.queue_limiter, &self.limiter, available)
                        .await;
                    Ok(())
                })
                .await?;
                let (start, count) = self.reserve(index, available)?;
                if count == 0 {
                    return if ranges {
                        Ok(SegmentOutcome::Complete)
                    } else {
                        Err(EngineError::RestartRequired)
                    };
                }
                // Each worker has a separate, independently positioned file handle.
                // The reservation prevents a split from moving this worker's end inward
                // over an ongoing write. Wait for the write before reporting progress.
                file.write_all(&chunk[offset..offset + count]).await?;
                file.flush().await?;
                self.advance_write(index, start + count as u64)?;
                self.checkpoint_segment(index, file, false).await?;
                offset += count;
            }
        }
    }

    fn is_slow_segment(&self, index: u8) -> Result<bool> {
        if [
            &self.engine.global_limiter,
            &self.queue_limiter,
            &self.limiter,
        ]
        .iter()
        .any(|limiter| limiter.rate().is_some())
        {
            return Ok(false);
        }
        let state = self.engine.lock();
        let segments = &state.job(self.id)?.segments;
        let current = &segments[&index];
        let (speed, count) = segments
            .values()
            .filter(|segment| segment.index != index && segment.state == SegmentState::Active)
            .fold((0_u64, 0_u64), |(speed, count), segment| {
                (speed.saturating_add(segment.speed), count + 1)
            });
        let average = speed.checked_div(count).unwrap_or_default();
        Ok(average >= 64 * 1024
            && current.speed < average / 5
            && current
                .end
                .is_some_and(|end| end - current.cursor >= SPLIT_THRESHOLD / 4))
    }

    fn park_slow_segment(&self, index: u8) -> Result<bool> {
        let mut concurrency = self.concurrency.lock().unwrap();
        if concurrency.active_workers <= concurrency.retiring_workers + 1 {
            return Ok(false);
        }
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        if !has_active_peer(&job.segments, index) {
            return Ok(false);
        }
        let mut pending = pending_segment(&job.segments[&index]);
        let end = pending.end.unwrap();
        let remaining = end - pending.cursor;
        if remaining >= SPLIT_THRESHOLD {
            let (upper_index, merge) = free_index(&job.segments)?;
            let split = pending.cursor + remaining / 2;
            pending.end = Some(split);
            let upper = Segment::new(upper_index, split, Some(end), SegmentState::Pending);
            let mut changed = vec![&pending, &upper];
            let removed = merge.as_ref().map(|(merged, removed)| {
                changed.push(merged);
                *removed
            });
            db.edit_segments(self.id, &changed, removed)?;
            if let Some((merged, removed)) = merge {
                job.segments.remove(&removed);
                job.segments.insert(merged.index, merged);
            }
            job.segments.insert(upper_index, upper);
            let _ = self.engine.events.send(EngineEvent::SegmentSplit {
                transfer_id: self.id.into(),
                lower_index: index,
                upper_index,
                split_point: split,
            });
        } else {
            db.edit_segments(self.id, &[&pending], None)?;
        }
        job.segments.insert(index, pending);
        concurrency.retiring_workers += 1;
        Ok(true)
    }

    fn remaining(&self, index: u8, maximum: usize) -> Result<usize> {
        let state = self.engine.lock();
        Ok(available(&state.job(self.id)?.segments[&index], maximum))
    }

    fn reserve(&self, index: u8, maximum: usize) -> Result<(u64, usize)> {
        let mut state = self.engine.lock();
        let (_, job) = state.job_mut(self.id)?;
        let segment = job.segments.get_mut(&index).unwrap();
        let count = available(segment, maximum);
        if segment.cursor > i64::MAX as u64 - count as u64 {
            return Err(EngineError::InvalidResponse(
                "download exceeds supported size",
            ));
        }
        segment.reserved_end = segment.cursor + count as u64;
        Ok((segment.cursor, count))
    }

    fn advance_write(&self, index: u8, cursor: u64) -> Result<()> {
        let mut state = self.engine.lock();
        let (_, job) = state.job_mut(self.id)?;
        let segment = job.segments.get_mut(&index).unwrap();
        debug_assert_eq!(cursor, segment.reserved_end);
        debug_assert!(segment.end.is_none_or(|end| cursor <= end));
        segment.cursor = cursor;
        job.record.updated_at = Utc::now();
        self.has_written.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn checkpoint_segment(&self, index: u8, file: &mut File, force: bool) -> Result<()> {
        let (start, cursor, durable_cursor) = {
            let state = self.engine.lock();
            let segment = &state.job(self.id)?.segments[&index];
            (segment.start, segment.cursor, segment.durable_cursor())
        };
        if !checkpoint_due(cursor, durable_cursor, force) {
            return Ok(());
        }
        let checkpoint = async {
            file.sync_data().await?;
            output::checkpoint_boundary(file, start, cursor).await
        }
        .await;
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        let segment = job.segments.get_mut(&index).unwrap();
        let saved = checkpoint.and_then(|latest| {
            let mut updated = segment.clone();
            updated.durable = Some(DurableProgress {
                latest,
                previous: segment.durable.as_ref().map(|old| old.latest.clone()),
            });
            db.save_cursor(self.id, &updated)?;
            *segment = updated;
            Ok(())
        });
        if saved.is_err() {
            segment.cursor = durable_cursor;
            segment.reserved_end = durable_cursor;
            segment.sample_cursor = segment.sample_cursor.min(durable_cursor);
        }
        saved
    }

    fn finish_segment(&self, index: u8, ranges: bool) -> Result<(Option<u8>, bool)> {
        let retire = self.try_retire_for_cap(index);
        let can_continue = !retire;
        let mut state = self.engine.lock();
        let (db, job) = state.job_mut(self.id)?;
        let mut complete = job.segments[&index].clone();
        debug_assert!(complete.end.is_none_or(|end| end == complete.cursor));
        let stealing_speed = complete.measured_speed().filter(|&speed| speed > 0);
        complete.end = Some(complete.cursor);
        complete.state = SegmentState::Completed;
        complete.reset_speed_tracking();
        let mut record = job.record.clone();
        if record.total.is_none() {
            record.total = complete.end;
            let segments = [(index, complete)].into();
            db.replace_segments(&record, &segments)?;
            job.record = record;
            job.segments = segments;
            return Ok((None, retire));
        }

        if let Some(pending) = job
            .segments
            .values()
            .find(|segment| can_continue && segment.state == SegmentState::Pending)
        {
            let mut pending = pending.clone();
            pending.state = SegmentState::Active;
            pending.reset_speed_tracking();
            let next_index = pending.index;
            db.edit_segments(self.id, &[&complete, &pending], None)?;
            job.segments.insert(index, complete);
            job.segments.insert(next_index, pending);
            return Ok((Some(next_index), false));
        }

        let decision = (ranges && can_continue)
            .then(|| {
                let candidates: Vec<SplitCandidate> = job
                    .segments
                    .values()
                    .filter(|segment| {
                        segment.index != index && segment.state == SegmentState::Active
                    })
                    .filter_map(|segment| {
                        Some(SplitCandidate {
                            index: segment.index,
                            cursor: segment.cursor,
                            reserved_end: segment.reserved_end,
                            end: segment.end?,
                            speed_bps: segment.measured_speed(),
                        })
                    })
                    .collect();
                let all_active_speeds: Vec<u64> = job
                    .segments
                    .values()
                    .filter(|segment| {
                        segment.index != index && segment.state == SegmentState::Active
                    })
                    .map(|segment| segment.speed)
                    .collect();
                select_speed_weighted_split(&candidates, &all_active_speeds, stealing_speed)
            })
            .flatten();
        let Some(decision) = decision else {
            db.edit_segments(self.id, &[&complete], None)?;
            job.segments.insert(index, complete);
            return Ok((None, retire));
        };

        let mut lower = job.segments[&decision.donor_index].clone();
        let split_point = decision.split_point;
        // Split clamping guarantees the existing worker retains its write reservation.
        debug_assert!(lower.reserved_end <= split_point);
        let old_end = lower.end.replace(split_point);
        let (next_index, merge) = free_index(&job.segments)?;
        let upper = Segment::new(next_index, split_point, old_end, SegmentState::Active);
        let mut changed = vec![&complete, &lower, &upper];
        let removed = merge.as_ref().map(|(merged, removed)| {
            changed.push(merged);
            *removed
        });
        db.edit_segments(self.id, &changed, removed)?;
        if let Some((merged, removed)) = merge {
            job.segments.remove(&removed);
            job.segments.insert(merged.index, merged);
        }
        let lower_index = lower.index;
        for segment in [complete, lower, upper] {
            job.segments.insert(segment.index, segment);
        }
        let _ = self.engine.events.send(EngineEvent::SegmentSplit {
            transfer_id: self.id.into(),
            lower_index,
            upper_index: next_index,
            split_point,
        });
        Ok((Some(next_index), false))
    }

    async fn finalize(&self, stop: &Stop) -> Result<OwnedMutexGuard<()>> {
        stop.check()?;
        let record = self.engine.lock().job(self.id)?.record.clone();
        let for_check = record.clone();
        let cancel = stop.clone();
        let mark = self
            .engine
            .mark_downloads
            .load(std::sync::atomic::Ordering::Relaxed);
        let verification = tokio::task::spawn_blocking(move || {
            output::prepare_commit(&for_check, mark, || cancel.check())
        })
        .await??;
        {
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            let mut record = job.record.clone();
            record.sha256_verified = verification.sha256_verified;
            if let Some(mismatch) = verification.mismatch {
                let empty = Segments::new();
                db.replace_segments(&record, &empty)?;
                db.checkpoint(false)?;
                job.record = record;
                job.segments = empty;
                return Err(EngineError::ChecksumMismatch(mismatch));
            }
            db.save_record(&record)?;
            job.record = record.clone();
            stop.check()?;
        }
        let output_guard = Arc::clone(&self.engine.outputs).lock_owned().await;
        let filename = record.filename;
        for number in 0.. {
            stop.check()?;
            let candidate = output::numbered_filename(&filename, number);
            let target = slipstream_protocol::safe_join_under(&record.save_dir, &candidate)?;
            if !record.overwrite_existing {
                match tokio::fs::symlink_metadata(&target).await {
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let record = {
                let mut state = self.engine.lock();
                let (db, job) = state.job_mut(self.id)?;
                let mut record = job.record.clone();
                record.filename = candidate;
                // Persist this candidate before moving it so recovery can find the output.
                record.commit_digest = Some(verification.digest.clone());
                db.save_record(&record)?;
                db.checkpoint(false)?;
                job.record = record.clone();
                record
            };
            match output::commit(&record).await {
                // The supervisor releases the guard after it publishes ownership in SQLite.
                Ok(()) => return Ok(output_guard),
                Err(EngineError::Io(error))
                    if !record.overwrite_existing
                        && error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        unreachable!("filename suffixes are unbounded")
    }

    fn keep_requested(&self) -> bool {
        self.engine
            .lock()
            .running
            .get(self.id)
            .is_some_and(|run| run.desired == Some(TransferStatus::Completed))
    }

    async fn finalize_kept_stream(&self, plan: &Plan) -> Result<OwnedMutexGuard<()>> {
        let cursor = {
            let state = self.engine.lock();
            let job = state.job(self.id)?;
            if job.record.ranges || job.segments.len() != 1 {
                return Err(EngineError::InvalidState("transfer is not a stream"));
            }
            job.segments[&0].cursor
        };
        let file = OpenOptions::new().write(true).open(&plan.part).await?;
        if file.metadata().await?.len() < cursor {
            return Err(EngineError::InvalidState(
                "stream part is shorter than its saved cursor",
            ));
        }
        file.set_len(cursor).await?;
        file.sync_all().await?;
        drop(file);
        {
            let mut state = self.engine.lock();
            let (db, job) = state.job_mut(self.id)?;
            let mut record = job.record.clone();
            let mut segments = job.segments.clone();
            let segment = segments
                .get_mut(&0)
                .ok_or(EngineError::InvalidState("stream has no saved segment"))?;
            segment.end = Some(segment.cursor);
            segment.state = SegmentState::Completed;
            segment.reset_speed_tracking();
            record.total = segment.end;
            record.expected_sha256 = None;
            record.expected_md5 = None;
            db.replace_segments(&record, &segments)?;
            job.record = record;
            job.segments = segments;
        }
        let (_keep, transfer) = watch::channel(false);
        self.finalize(&Stop {
            group: transfer.clone(),
            transfer,
        })
        .await
    }
}

fn apply_site_authorization(
    source: &mut Source,
    authorization: Option<&Arc<crate::SiteAuthorization>>,
) {
    if source.url.scheme() == "https" && !source.headers.contains_key(AUTHORIZATION) {
        if let Some(header) = authorization.and_then(|lookup| lookup(&source.url)) {
            source.headers.insert(AUTHORIZATION, header);
        }
    }
}

fn checkpoint_due(cursor: u64, durable_cursor: u64, force: bool) -> bool {
    let pending = cursor - durable_cursor;
    pending != 0 && (force || pending >= CHECKPOINT_BYTES)
}

fn worker_cap(engine: &Inner, http: &Http, url: &Url, configured: u8) -> usize {
    let site_cap = http
        .rules
        .matching_rule(url)
        .and_then(|rule| rule.max_connections);
    let learned = url.host_str().and_then(|host| engine.host_limits.get(host));
    usize::from(
        site_cap
            .into_iter()
            .chain(learned)
            .fold(configured, u8::min)
            .max(1),
    )
}

fn retry_delay(retry: u32, single_worker: bool, error: &EngineError) -> Duration {
    let millis = if single_worker {
        match retry {
            0 => 500,
            1 => 1500,
            _ => 3000,
        }
    } else {
        100 * 2_u64.pow(retry)
    };
    Duration::from_millis(millis).max(error.retry_after())
}

fn pending_segment(segment: &Segment) -> Segment {
    let mut pending = segment.clone();
    pending.state = SegmentState::Pending;
    pending.reset_speed_tracking();
    pending
}

fn has_active_peer(segments: &Segments, index: u8) -> bool {
    segments
        .values()
        .any(|segment| segment.index != index && segment.state == SegmentState::Active)
}

fn is_parallel_backdown_error(error: &EngineError) -> bool {
    match error {
        EngineError::Status { status, .. } => {
            status.as_u16() >= 400 && *status != StatusCode::PRECONDITION_FAILED
        }
        EngineError::Http(_) => true,
        EngineError::Io(io_err) => io_err.kind() == io::ErrorKind::UnexpectedEof,
        _ => false,
    }
}

fn should_learn_host_cap(error: &EngineError) -> bool {
    match error {
        EngineError::Status { status, .. } => {
            matches!(
                *status,
                StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
            ) || matches!(status.as_u16(), 421 | 460..=499 | 509 | 520..=530)
        }
        EngineError::Http(_) => true,
        EngineError::Io(error) => error.kind() == io::ErrorKind::UnexpectedEof,
        _ => false,
    }
}

fn record_restart(slot: &Mutex<Option<RestartReason>>, reason: RestartReason) {
    let mut guard = slot.lock().unwrap();
    if *guard != Some(RestartReason::RepresentationChanged) {
        *guard = Some(reason);
    }
}

fn available(segment: &Segment, maximum: usize) -> usize {
    segment.end.map_or(maximum, |end| {
        (end - segment.cursor).min(maximum as u64) as usize
    })
}

fn partition(total: Option<u64>, ranges: bool, max_connections: u8) -> Segments {
    match total {
        Some(0) => [(0, Segment::new(0, 0, total, SegmentState::Completed))].into(),
        Some(total) if ranges => {
            let count = total.min(u64::from(max_connections));
            let width = total / count;
            let extras = total % count;
            let boundary = |index: u64| index * width + index.min(extras);
            (0..count)
                .map(|index| {
                    let start = boundary(index);
                    let end = boundary(index + 1);
                    let index = index as u8;
                    (
                        index,
                        Segment::new(index, start, Some(end), SegmentState::Pending),
                    )
                })
                .collect()
        }
        _ => [(0, Segment::new(0, 0, total, SegmentState::Pending))].into(),
    }
}

fn free_index(segments: &Segments) -> Result<(u8, Option<(Segment, u8)>)> {
    if let Some(index) = (0..=u8::MAX).find(|index| !segments.contains_key(index)) {
        return Ok((index, None));
    }
    // Recycle a protocol index only after coalescing adjacent completed spans.
    // At most 32 indices are in use by workers, so there is a completed pair.
    let mut ordered: Vec<_> = segments.values().collect();
    ordered.sort_by_key(|segment| segment.start);
    for pair in ordered.windows(2) {
        let (first, second) = (pair[0], pair[1]);
        if first.state == SegmentState::Completed
            && second.state == SegmentState::Completed
            && first.end == Some(second.start)
        {
            let mut merged = first.clone();
            merged.end = second.end;
            merged.cursor = second.cursor;
            merged.reserved_end = second.cursor;
            merged.sample_cursor = second.cursor;
            merged.durable = first
                .durable
                .as_ref()
                .zip(second.durable.as_ref())
                .filter(|(a, b)| {
                    a.latest.cursor == first.cursor
                        && b.latest.cursor == second.cursor
                        && first.cursor - first.start >= output::BOUNDARY_BYTES
                        && second.cursor - second.start >= output::BOUNDARY_BYTES
                })
                .map(|(a, b)| DurableProgress {
                    latest: crate::storage::DurableBoundary {
                        cursor: second.cursor,
                        first: a.latest.first,
                        last: b.latest.last,
                    },
                    previous: Some(a.latest.clone()),
                });
            return Ok((second.index, Some((merged, second.index))));
        }
    }
    Err(EngineError::InvalidState(
        "no reusable completed segment index",
    ))
}

async fn verify_resume_extents(
    file: &mut File,
    segments: &mut Segments,
    total: u64,
) -> Result<bool> {
    let mut ordered: Vec<_> = segments.values_mut().collect();
    ordered.sort_unstable_by_key(|segment| segment.start);
    let mut extent = 0;
    for segment in ordered {
        let Some(end) = segment.end else {
            return Ok(false);
        };
        if segment.start != extent || end <= extent || end > total {
            return Ok(false);
        }
        extent = end;
        let mut verified = None;
        if let Some(progress) = segment.durable.take() {
            let mut candidates = [Some(progress.latest), progress.previous]
                .into_iter()
                .flatten();
            while let Some(saved) = candidates.next() {
                if saved.cursor <= segment.start || saved.cursor > end {
                    continue;
                }
                let current = match output::checkpoint_boundary(file, segment.start, saved.cursor)
                    .await
                {
                    Ok(current) => current,
                    Err(EngineError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof => {
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
                if current.first == saved.first && current.last == saved.last {
                    let previous = candidates
                        .next()
                        .filter(|prior| prior.cursor < saved.cursor);
                    verified = Some(DurableProgress {
                        latest: saved,
                        previous,
                    });
                    break;
                }
            }
        }
        segment.cursor = verified
            .as_ref()
            .map_or(segment.start, |saved| saved.latest.cursor);
        segment.reserved_end = segment.cursor;
        segment.sample_cursor = segment.cursor;
        segment.durable = verified;
    }
    Ok(extent == total)
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[tokio::test]
    async fn checkpoint_batches_reduce_measured_disk_barriers() {
        use crate::ranges::StagedFile;
        let chunk = [0x5a; WRITE_SIZE];
        let blocks = CHECKPOINT_BYTES.div_ceil(WRITE_SIZE as u64) + 1;
        let measure = |per_write| async move {
            let (_staged, mut file) = StagedFile::create(&std::env::temp_dir()).await.unwrap();
            let start = std::time::Instant::now();
            let mut durable = 0;
            let mut barriers = 0;
            for number in 1..=blocks {
                file.write_all(&chunk).await.unwrap();
                file.flush().await.unwrap();
                let cursor = number * WRITE_SIZE as u64;
                if checkpoint_due(cursor, durable, per_write || number == blocks) {
                    file.sync_data().await.unwrap();
                    output::checkpoint_boundary(&mut file, 0, cursor)
                        .await
                        .unwrap();
                    durable = cursor;
                    barriers += 1;
                }
            }
            assert_eq!(durable, blocks * WRITE_SIZE as u64);
            (barriers, start.elapsed())
        };
        let per_write = measure(true).await;
        let batched = measure(false).await;
        eprintln!("durable checkpoint fixture: per-write {per_write:?}, 4 MiB batches {batched:?}");
        assert_eq!(per_write.0, blocks);
        assert_eq!(batched.0, 2);
    }

    #[test]
    fn apply_site_authorization_preserves_explicit_primary_and_authorizes_cross_origin_https_mirrors(
    ) {
        use reqwest::header::HeaderValue;
        use std::collections::HashMap;

        let mut primary_headers = HashMap::new();
        primary_headers.insert("Authorization".into(), "Bearer primary-explicit".into());
        let primary = Source::new(
            "https://primary.example/archive.bin",
            &primary_headers,
            None,
            false,
        )
        .unwrap();

        let provider: Arc<crate::SiteAuthorization> = Arc::new(|url: &Url| match url.host_str() {
            Some("primary.example") => Some(HeaderValue::from_static("Bearer primary-vault")),
            Some("mirror.example") => Some(HeaderValue::from_static("Bearer mirror-vault")),
            _ => None,
        });

        let mut primary_src = primary.clone();
        apply_site_authorization(&mut primary_src, Some(&provider));
        assert_eq!(
            primary_src.headers.get(AUTHORIZATION).unwrap(),
            "Bearer primary-explicit"
        );

        let mut same_origin_mirror = primary
            .for_isolated_mirror("https://primary.example/alt/archive.bin", false)
            .unwrap();
        apply_site_authorization(&mut same_origin_mirror, Some(&provider));
        assert_eq!(
            same_origin_mirror.headers.get(AUTHORIZATION).unwrap(),
            "Bearer primary-explicit"
        );

        let mut cross_origin_https = primary
            .for_isolated_mirror("https://mirror.example/archive.bin", false)
            .unwrap();
        assert!(!cross_origin_https.headers.contains_key(AUTHORIZATION));
        apply_site_authorization(&mut cross_origin_https, Some(&provider));
        assert_eq!(
            cross_origin_https.headers.get(AUTHORIZATION).unwrap(),
            "Bearer mirror-vault"
        );

        let mut cross_origin_http = primary
            .for_isolated_mirror("http://mirror.example/archive.bin", false)
            .unwrap();
        apply_site_authorization(&mut cross_origin_http, Some(&provider));
        assert!(!cross_origin_http.headers.contains_key(AUTHORIZATION));
    }
}
