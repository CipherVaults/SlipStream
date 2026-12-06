use super::{created, error_response, message, AppState, ScrubbedRequest};
use slipstream_engine::ExtendedHttpOptions;
use slipstream_protocol::{AddHttpDownloadRequest, NativeBridgeResponse};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{sync::watch, time::Instant};
use uuid::Uuid;

const TTL_MS: u64 = 120_000;
const RETAIN_OUTCOME: Duration = Duration::from_secs(30 * 60);
const CAPACITY: usize = 512;

#[derive(Clone, Copy)]
pub(super) enum Outcome {
    Created,
    PendingConfirmation,
    Canceled,
    Expired,
    Failed,
}

enum Entry {
    Reserved(Instant, Box<ScrubbedRequest>, String),
    Canceled(Instant),
    Committing(watch::Receiver<Option<Outcome>>),
    Settled(Instant, Outcome),
}

#[derive(Default)]
pub(super) struct Handoffs(HashMap<Uuid, Entry>);

fn deadline(expires_at_ms: u64, wall_ms: u64, now: Instant) -> Option<Instant> {
    let remaining = expires_at_ms.checked_sub(wall_ms)?;
    (1..=TTL_MS)
        .contains(&remaining)
        .then(|| now + Duration::from_millis(remaining))
}

fn ack() -> NativeBridgeResponse {
    NativeBridgeResponse::Ack {
        ok: true,
        message: None,
    }
}

fn unavailable() -> NativeBridgeResponse {
    error_response(
        "handoff_unavailable",
        "The desktop reservation expired or was canceled.",
    )
}

fn outcome_response(id: Uuid, outcome: Outcome) -> NativeBridgeResponse {
    match outcome {
        Outcome::Created => created(id.to_string()),
        Outcome::PendingConfirmation => error_response(
            "handoff_pending",
            "The desktop is waiting for download confirmation.",
        ),
        Outcome::Canceled => error_response("handoff_canceled", "Canceled in SlipStream."),
        Outcome::Expired => unavailable(),
        Outcome::Failed => error_response(
            "handoff_failed",
            "The desktop could not take ownership of the download.",
        ),
    }
}

impl Handoffs {
    fn settle(&mut self, id: Uuid, outcome: Outcome) {
        self.0
            .insert(id, Entry::Settled(Instant::now() + RETAIN_OUTCOME, outcome));
    }

    fn finish_commit(&mut self, id: Uuid, outcome: Outcome) -> Outcome {
        // Confirmation can finish on the UI thread before the opening request returns.
        if let Some(Entry::Settled(_, confirmed)) = self.0.get(&id) {
            return *confirmed;
        }
        self.settle(id, outcome);
        outcome
    }

    fn resolve_confirmation(&mut self, id: Uuid, outcome: Outcome) {
        if matches!(
            self.0.get(&id),
            Some(Entry::Committing(_) | Entry::Settled(_, Outcome::PendingConfirmation))
        ) {
            self.settle(id, outcome);
        }
    }

    pub(super) fn next_expiration(&self) -> Option<Instant> {
        self.0
            .values()
            .filter_map(|entry| match entry {
                Entry::Reserved(expiry, ..)
                | Entry::Canceled(expiry)
                | Entry::Settled(expiry, _) => Some(*expiry),
                Entry::Committing(_) => None,
            })
            .min()
    }

    pub(super) fn expire(&mut self, now: Instant) {
        self.0.retain(|_, entry| match entry {
            Entry::Reserved(expiry, ..) | Entry::Canceled(expiry) | Entry::Settled(expiry, _) => {
                now < *expiry
            }
            Entry::Committing(_) => true,
        });
    }

    fn reserve(
        &mut self,
        id: Uuid,
        expiry: Instant,
        mut request: ScrubbedRequest,
        filename: String,
    ) -> NativeBridgeResponse {
        let now = Instant::now();
        self.expire(now);
        if expiry <= now {
            return unavailable();
        }
        if let Some(entry) = self.0.get(&id) {
            return if matches!(entry, Entry::Canceled(_)) {
                unavailable()
            } else {
                ack()
            };
        }
        if self.0.len() >= CAPACITY {
            return error_response("busy", "Too many browser handoffs. Try again shortly.");
        }
        let fields = request.0.as_mut().expect("reserved request");
        fields.overwrite_existing = false;
        self.0
            .insert(id, Entry::Reserved(expiry, Box::new(request), filename));
        ack()
    }

    fn cancel(&mut self, id: Uuid, expiry: Option<Instant>) -> NativeBridgeResponse {
        self.expire(Instant::now());
        match self.0.get(&id) {
            Some(Entry::Committing(_) | Entry::Settled(..)) => {
                return error_response(
                    "handoff_already_committed",
                    "The desktop is taking ownership of this download.",
                );
            }
            Some(Entry::Canceled(_)) => return ack(),
            Some(Entry::Reserved(reserved, ..)) => {
                self.0.insert(id, Entry::Canceled(*reserved));
            }
            None => {
                if let Some(expiry) = expiry.filter(|_| self.0.len() < CAPACITY) {
                    self.0.insert(id, Entry::Canceled(expiry));
                }
            }
        }
        ack()
    }
}

impl AppState {
    pub(super) fn prepare_http_handoff(
        &self,
        id: Uuid,
        expires_at_ms: u64,
        request: AddHttpDownloadRequest,
    ) -> super::Result<NativeBridgeResponse> {
        let mut request = ScrubbedRequest(Some(request));
        let Some(expiry) = deadline(expires_at_ms, wall_ms(), Instant::now()) else {
            return Ok(unavailable());
        };
        let fields = request.0.as_mut().expect("HTTP handoff request");
        if fields.save_dir.is_some() {
            return Err("browser requests cannot override save_dir".into());
        }
        let (url, filename) = self.engine.preview_http_request(fields).map_err(message)?;
        fields.url = url;
        if *self.stop.borrow() {
            return Ok(unavailable());
        }
        let response = self
            .handoffs
            .lock()
            .unwrap()
            .reserve(id, expiry, request, filename);
        self.pending_changed.notify_one();
        Ok(response)
    }

    pub(super) fn cancel_http_handoff(&self, id: Uuid, expires_at_ms: u64) -> NativeBridgeResponse {
        let response = self
            .handoffs
            .lock()
            .unwrap()
            .cancel(id, deadline(expires_at_ms, wall_ms(), Instant::now()));
        self.pending_changed.notify_one();
        response
    }

    pub(super) async fn commit_http_handoff(self: &Arc<Self>, id: Uuid) -> NativeBridgeResponse {
        let mut result = {
            let mut handoffs = self.handoffs.lock().unwrap();
            handoffs.expire(Instant::now());
            match handoffs.0.get(&id) {
                Some(Entry::Settled(_, result)) => return outcome_response(id, *result),
                Some(Entry::Committing(result)) => result.clone(),
                Some(Entry::Canceled(_)) => return unavailable(),
                Some(Entry::Reserved(..)) => {
                    let Some(Entry::Reserved(_, request, filename)) = handoffs.0.remove(&id) else {
                        unreachable!("reserved handoff under lock");
                    };
                    let (notify, result) = watch::channel(None);
                    handoffs.0.insert(id, Entry::Committing(result.clone()));
                    let app = self.clone();
                    // Keep ownership processing alive if the browser or native host loses its reply.
                    tokio::spawn(async move {
                        let outcome = app
                            .finish_http_handoff(id, *request, filename)
                            .await
                            .unwrap_or(Outcome::Failed);
                        let outcome = app.handoffs.lock().unwrap().finish_commit(id, outcome);
                        app.pending_changed.notify_one();
                        notify.send_replace(Some(outcome));
                    });
                    result
                }
                None => {
                    if self.engine.snapshot(&id.to_string()).is_ok() {
                        return outcome_response(id, Outcome::Created);
                    }
                    return unavailable();
                }
            }
        };
        let outcome = result.wait_for(Option::is_some).await.map(|value| *value);
        match outcome {
            Ok(value) => outcome_response(id, value.expect("settled handoff")),
            Err(_) => error_response(
                "pipe_unavailable",
                "The desktop handoff result is unavailable.",
            ),
        }
    }

    pub(super) fn resolve_handoff_confirmation(&self, pending_id: &str, outcome: Outcome) {
        if let Ok(id) = Uuid::parse_str(pending_id) {
            self.handoffs
                .lock()
                .unwrap()
                .resolve_confirmation(id, outcome);
            self.pending_changed.notify_one();
        }
    }

    async fn finish_http_handoff(
        &self,
        id: Uuid,
        mut request: ScrubbedRequest,
        filename: String,
    ) -> super::Result<Outcome> {
        let _operation = self.operation().await?;
        let settings = self.settings();
        if settings.show_download_dialog && self.ui.supports_dialogs() {
            // The confirmation owns the same ID that the engine will use if accepted.
            self.stage_http_download(
                request.0.take().expect("reserved request"),
                filename,
                &settings,
                Some(id),
            )?;
            return Ok(Outcome::PendingConfirmation);
        }
        self.enqueue_http(
            request,
            &settings,
            ExtendedHttpOptions {
                transfer_id: Some(id),
                ..ExtendedHttpOptions::default()
            },
        )
        .await?;
        Ok(Outcome::Created)
    }
}

fn wall_ms() -> u64 {
    chrono::Utc::now()
        .timestamp_millis()
        .try_into()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ScrubbedRequest {
        ScrubbedRequest(Some(AddHttpDownloadRequest {
            url: "https://example.test/archive.zip".into(),
            ..Default::default()
        }))
    }

    #[test]
    fn late_reservations_expire_and_cancellation_cannot_be_reordered() {
        let id = Uuid::new_v4();
        let now = Instant::now();
        let expiry = now + Duration::from_secs(60);
        let mut handoffs = Handoffs::default();
        assert!(deadline(999, 1000, now).is_none());
        assert!(deadline(1000 + TTL_MS + 1, 1000, now).is_none());
        assert!(
            matches!(handoffs.reserve(id, now, request(), "archive.zip".into()),
            NativeBridgeResponse::Error { code, .. } if code == "handoff_unavailable")
        );
        assert!(matches!(
            handoffs.cancel(id, Some(expiry)),
            NativeBridgeResponse::Ack { ok: true, .. }
        ));
        assert!(
            matches!(handoffs.reserve(id, expiry, request(), "archive.zip".into()),
            NativeBridgeResponse::Error { code, .. } if code == "handoff_unavailable")
        );
        let other = Uuid::new_v4();
        assert!(matches!(
            handoffs.reserve(other, expiry, request(), "archive.zip".into()),
            NativeBridgeResponse::Ack { ok: true, .. }
        ));
        handoffs.expire(expiry);
        assert!(handoffs.0.is_empty());
    }

    #[test]
    fn a_pending_dialog_does_not_claim_ownership_or_override_a_user_decision() {
        let mut handoffs = Handoffs::default();
        for (decision, expected) in [
            (Outcome::Created, "created"),
            (Outcome::Canceled, "handoff_canceled"),
            (Outcome::Expired, "handoff_unavailable"),
        ] {
            for before_open_returns in [true, false] {
                let id = Uuid::new_v4();
                handoffs
                    .0
                    .insert(id, Entry::Committing(watch::channel(None).1));
                if !before_open_returns {
                    let outcome = handoffs.finish_commit(id, Outcome::PendingConfirmation);
                    assert!(matches!(outcome_response(id, outcome),
                        NativeBridgeResponse::Error { code, .. } if code == "handoff_pending"));
                }
                handoffs.resolve_confirmation(id, decision);
                let outcome = handoffs.finish_commit(id, Outcome::PendingConfirmation);
                match outcome_response(id, outcome) {
                    NativeBridgeResponse::TransferCreated { transfer_id } => {
                        assert_eq!(expected, "created");
                        assert_eq!(transfer_id, id.to_string());
                    }
                    NativeBridgeResponse::Error { code, .. } => assert_eq!(code, expected),
                    other => panic!("unexpected confirmation result: {other:?}"),
                }
            }
        }
    }
}
