use crate::{
    framing::{read_frame, write_frame},
    pipe::{error_response, PipeClient},
    token::SessionToken,
};
use slipstream_protocol::{
    NativeBridgeRequest, NativeBridgeResponse, NativeRequestEnvelope, NativeResponseEnvelope,
};
use std::{
    collections::HashMap,
    future::Future,
    io::{self, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    runtime::Runtime,
    sync::{mpsc, oneshot, Semaphore},
    time::{timeout_at, Instant},
};

const STATUS_LIMIT: usize = 1;
const CONTROL_LIMIT: usize = 4;
const HANDOFF_LIMIT: usize = 4;
const WORK_LIMIT: usize = 6;
const MAX_REQUEST_ID: usize = 64;

struct Dispatch {
    status: Arc<Semaphore>,
    control: Arc<Semaphore>,
    handoff: Arc<Semaphore>,
    work: Arc<Semaphore>,
    active: Mutex<HashMap<String, Option<oneshot::Sender<()>>>>,
}

impl Default for Dispatch {
    fn default() -> Self {
        Self {
            status: Arc::new(Semaphore::new(STATUS_LIMIT)),
            control: Arc::new(Semaphore::new(CONTROL_LIMIT)),
            handoff: Arc::new(Semaphore::new(HANDOFF_LIMIT)),
            work: Arc::new(Semaphore::new(WORK_LIMIT)),
            active: Mutex::default(),
        }
    }
}

impl Dispatch {
    fn cancel(&self, id: &str) {
        if let Some(signal) = self
            .active
            .lock()
            .unwrap()
            .get_mut(id)
            .and_then(Option::take)
        {
            let _ = signal.send(());
        }
    }

    fn submit<F: Future<Output = NativeBridgeResponse> + Send + 'static>(
        self: &Arc<Self>,
        runtime: &Runtime,
        envelope: NativeRequestEnvelope,
        output: &mpsc::Sender<NativeResponseEnvelope>,
        run: impl FnOnce(NativeBridgeRequest) -> F + Send + 'static,
    ) -> io::Result<()> {
        let id = envelope.request_id.expect("correlated request");
        let mut active = self.active.lock().unwrap();
        if active.contains_key(&id) {
            return Ok(());
        }
        if id.is_empty() || id.len() > MAX_REQUEST_ID {
            drop(active);
            return send_output(
                output,
                Some(id),
                error_response("invalid_request_id", "Invalid request ID"),
            );
        }
        let (lane, max_ms) = match envelope.request {
            NativeBridgeRequest::GetStatus | NativeBridgeRequest::Ping => (&self.status, 4_000),
            NativeBridgeRequest::PauseTransfer { .. }
            | NativeBridgeRequest::ResumeTransfer { .. }
            | NativeBridgeRequest::OpenDesktopWindow { .. } => (&self.control, 12_000),
            NativeBridgeRequest::PrepareHttpHandoff { .. }
            | NativeBridgeRequest::CommitHttpHandoff { .. }
            | NativeBridgeRequest::CancelHttpHandoff { .. } => (&self.handoff, 12_000),
            _ => (&self.work, 40_000),
        };
        let Ok(permit) = lane.clone().try_acquire_owned() else {
            drop(active);
            return send_output(
                output,
                Some(id),
                error_response("busy", "SlipStream is busy. Try again shortly."),
            );
        };
        let (cancel, mut canceled) = oneshot::channel();
        active.insert(id.clone(), Some(cancel));
        drop(active);
        let dispatch = self.clone();
        let output = output.clone();
        let deadline = Instant::now()
            + Duration::from_millis(u64::from(
                envelope.timeout_ms.unwrap_or(max_ms).clamp(1, max_ms),
            ));
        runtime.spawn(async move {
            let _permit = permit;
            let response = tokio::select! {
                biased;
                _ = &mut canceled => None,
                result = timeout_at(deadline, run(envelope.request)) => Some(result.unwrap_or_else(|_| {
                    error_response("request_timeout", "SlipStream request timed out")
                })),
            };
            // Leave the ID occupied until completion, including when canceled.
            dispatch.active.lock().unwrap().remove(&id);
            if let Some(response) = response {
                let _ = output
                    .send(NativeResponseEnvelope {
                        request_id: Some(id),
                        response,
                    })
                    .await;
            }
        });
        Ok(())
    }
}

pub fn forward(
    input: &mut impl Read,
    output: &mut (impl Write + Send),
    pipe_name: &str,
    token_path: &Path,
    client_id: &str,
) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let dispatch = Arc::new(Dispatch::default());
    let (tx, mut rx) = mpsc::channel::<NativeResponseEnvelope>(24);
    let pipe_name: Arc<str> = pipe_name.into();
    let token_path: Arc<Path> = token_path.into();
    let client_id: Arc<str> = client_id.into();
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            while let Some(frame) = rx.blocking_recv() {
                if let Err(error) = write_frame(output, &frame) {
                    if error.kind() != io::ErrorKind::InvalidData {
                        return Err(error);
                    }
                    write_frame(
                        output,
                        &NativeResponseEnvelope {
                            request_id: frame.request_id,
                            response: error_response(
                                "response_too_large",
                                "Response exceeds the native messaging limit",
                            ),
                        },
                    )?;
                }
            }
            Ok(())
        });
        let read = (|| {
            let mut legacy = None;
            loop {
                let envelope = match read_frame::<NativeRequestEnvelope>(input) {
                    Ok(Some(envelope)) => envelope,
                    Ok(None) => return Ok(()),
                    Err(_) => {
                        return send_output(
                            &tx,
                            None,
                            error_response(
                                "invalid_frame",
                                "Invalid browser native messaging frame",
                            ),
                        )
                    }
                };
                if let NativeBridgeRequest::CancelNativeRequest { target_request_id } =
                    &envelope.request
                {
                    dispatch.cancel(target_request_id);
                } else if envelope.request_id.is_some() {
                    let (name, path, peer) =
                        (pipe_name.clone(), token_path.clone(), client_id.clone());
                    dispatch.submit(&runtime, envelope, &tx, |request| async move {
                        exchange(&mut None, &name, &path, &peer, &request).await
                    })?;
                } else {
                    // Legacy peers have one uncorrelated exchange at a time.
                    let response = runtime.block_on(exchange(
                        &mut legacy,
                        &pipe_name,
                        &token_path,
                        &client_id,
                        &envelope.request,
                    ));
                    send_output(&tx, None, response)?;
                }
            }
        })();
        dispatch.active.lock().unwrap().clear();
        drop(tx);
        read.and(writer.join().expect("native messaging writer panicked"))
    })
}

fn send_output(
    output: &mpsc::Sender<NativeResponseEnvelope>,
    request_id: Option<String>,
    response: NativeBridgeResponse,
) -> io::Result<()> {
    output
        .blocking_send(NativeResponseEnvelope {
            request_id,
            response,
        })
        .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "browser response pipe closed"))
}

async fn exchange(
    client: &mut Option<PipeClient>,
    pipe_name: &str,
    token_path: &Path,
    client_id: &str,
    request: &NativeBridgeRequest,
) -> NativeBridgeResponse {
    if matches!(request, NativeBridgeRequest::Authenticate { .. }) {
        return error_response(
            "invalid_request",
            "The native host authenticates on behalf of the browser",
        );
    }
    let connection = match client.take() {
        Some(connection) => Ok(connection),
        None => match SessionToken::read(token_path) {
            Ok(token) => PipeClient::connect(pipe_name, &token, client_id).await,
            Err(error) => Err(error),
        },
    };
    if let Ok(connection) = connection {
        if let Ok((connection, response)) = connection.request(request).await {
            *client = Some(connection);
            return response;
        }
    }
    // A request may already have reached the daemon. Never replay it here.
    error_response(
        "pipe_unavailable",
        "The SlipStream desktop connection is unavailable",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::{pending, ready};

    fn request(id: &str, request: NativeBridgeRequest) -> NativeRequestEnvelope {
        NativeRequestEnvelope {
            request_id: Some(id.into()),
            timeout_ms: None,
            request,
        }
    }

    fn ack() -> NativeBridgeResponse {
        NativeBridgeResponse::Ack {
            ok: true,
            message: None,
        }
    }

    fn receive(
        runtime: &Runtime,
        rx: &mut mpsc::Receiver<NativeResponseEnvelope>,
    ) -> NativeResponseEnvelope {
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap()
        })
    }

    fn runtime() -> Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn correlated_work_saturation_leaves_status_and_control_available() {
        use NativeBridgeRequest::*;
        let runtime = runtime();
        let dispatch = Arc::new(Dispatch::default());
        let (tx, mut rx) = mpsc::channel(10);
        let work = || ProbeMedia {
            url: "https://example.test/video".into(),
            playlist: None,
            headers: Default::default(),
        };
        let (complete, released) = oneshot::channel();
        dispatch
            .submit(
                &runtime,
                request("work-0", work()),
                &tx,
                move |_| async move {
                    released.await.unwrap();
                    ack()
                },
            )
            .unwrap();
        for index in 1..WORK_LIMIT {
            dispatch
                .submit(
                    &runtime,
                    request(&format!("work-{index}"), work()),
                    &tx,
                    |_| pending(),
                )
                .unwrap();
        }
        dispatch
            .submit(&runtime, request("overflow", work()), &tx, |_| async {
                panic!("work exceeded capacity")
            })
            .unwrap();
        let full = receive(&runtime, &mut rx);
        assert_eq!(full.request_id.as_deref(), Some("overflow"));
        assert!(
            matches!(full.response, NativeBridgeResponse::Error { code, .. } if code == "busy")
        );
        dispatch
            .submit(
                &runtime,
                request("status", GetStatus),
                &tx,
                |_| ready(ack()),
            )
            .unwrap();
        dispatch
            .submit(
                &runtime,
                request(
                    "pause",
                    PauseTransfer {
                        transfer_id: "fixture-id".into(),
                    },
                ),
                &tx,
                |_| ready(ack()),
            )
            .unwrap();
        let mut replies = [
            receive(&runtime, &mut rx).request_id.unwrap(),
            receive(&runtime, &mut rx).request_id.unwrap(),
        ];
        replies.sort();
        assert_eq!(replies, ["pause", "status"]);
        complete.send(()).unwrap();
        assert_eq!(
            receive(&runtime, &mut rx).request_id.as_deref(),
            Some("work-0")
        );
    }

    #[test]
    fn abort_drops_the_exchange_and_deadline_returns_a_correlated_timeout() {
        struct DropNotice(Option<oneshot::Sender<()>>);
        impl Drop for DropNotice {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let runtime = runtime();
        let dispatch = Arc::new(Dispatch::default());
        let (tx, mut rx) = mpsc::channel(4);
        let mut timed = request("timed", NativeBridgeRequest::Ping);
        timed.timeout_ms = Some(1);
        dispatch
            .submit(&runtime, timed, &tx, |_| pending())
            .unwrap();
        let timeout = receive(&runtime, &mut rx);
        assert_eq!(timeout.request_id.as_deref(), Some("timed"));
        assert!(
            matches!(timeout.response, NativeBridgeResponse::Error { code, .. } if code == "request_timeout")
        );

        let (dropped, drop_notice) = oneshot::channel();
        let (started, start_notice) = oneshot::channel();
        dispatch
            .submit(
                &runtime,
                request(
                    "aborted",
                    NativeBridgeRequest::OpenDesktopWindow {
                        open_picker_url: None,
                        headers: Default::default(),
                    },
                ),
                &tx,
                move |_| async move {
                    let _notice = DropNotice(Some(dropped));
                    started.send(()).unwrap();
                    pending().await
                },
            )
            .unwrap();
        runtime.block_on(start_notice).unwrap();
        runtime.block_on(async {
            dispatch.cancel("aborted");
            drop_notice.await.unwrap();
        });
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn legacy_stdio_replies_in_order_without_request_ids() {
        let mut input = Vec::new();
        write_frame(
            &mut input,
            &NativeBridgeRequest::Authenticate {
                client_id: "fixture".into(),
                token: "fixture".into(),
            },
        )
        .unwrap();
        write_frame(&mut input, &NativeBridgeRequest::Ping).unwrap();
        let mut output = Vec::new();
        forward(
            &mut input.as_slice(),
            &mut output,
            r"\\.\pipe\SlipStreamFixture",
            Path::new(""),
            "fixture",
        )
        .unwrap();
        let mut output = output.as_slice();
        for expected in ["invalid_request", "pipe_unavailable"] {
            let reply = read_frame::<NativeResponseEnvelope>(&mut output)
                .unwrap()
                .unwrap();
            assert!(reply.request_id.is_none());
            assert!(
                matches!(reply.response, NativeBridgeResponse::Error { code, .. } if code == expected)
            );
        }
        assert!(output.is_empty());
    }
}
