#![cfg(windows)]

use slipstream_mcp::{DaemonBackend, McpBackend};
use slipstream_native_host::pipe::{error_response, PipeRequestHandler, PipeServer};
use slipstream_protocol::{
    ControlReply, ControlRequest, ControlStats, NativeBridgeRequest, NativeBridgeResponse,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

struct Handler;

impl PipeRequestHandler for Handler {
    async fn handle(&self, request: NativeBridgeRequest) -> NativeBridgeResponse {
        match request {
            NativeBridgeRequest::Control {
                request: ControlRequest::Stats,
            } => NativeBridgeResponse::Control {
                reply: ControlReply::Stats(ControlStats {
                    active: 42,
                    ..Default::default()
                }),
            },
            _ => error_response("invalid", "Unexpected request"),
        }
    }
}

#[tokio::test]
async fn daemon_backend_authenticates_and_exchanges_real_windows_pipe_frames() {
    let unique = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let pipe = format!(r"\\.\pipe\slipstream-step6-{unique}");
    let token = std::env::temp_dir().join(format!("slipstream-step6-{unique}.token"));
    let server = PipeServer::bind(&pipe, &token).unwrap();
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(async move {
        server
            .run(Handler, async {
                let _ = stopped.await;
            })
            .await
    });
    let backend = DaemonBackend::with_endpoint(pipe, token.clone());
    match backend.request(ControlRequest::Stats).await.unwrap() {
        ControlReply::Stats(stats) => assert_eq!(stats.active, 42),
        other => panic!("unexpected response: {other:?}"),
    }
    stop.send(()).unwrap();
    task.await.unwrap().unwrap();
    match std::fs::remove_file(token) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => panic!("{error}"),
    }
}

#[test]
fn portable_executable_does_not_use_the_installed_control_token() {
    use std::{fs, path::PathBuf, process::Command};

    struct TestDirectory(PathBuf);
    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    let dir = TestDirectory(std::env::temp_dir().join(format!(
        "slipstream-mcp-portable-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )));
    let installed = dir.0.join("local").join("SlipStream");
    let binary_dir = dir.0.join("bin");
    fs::create_dir_all(&installed).unwrap();
    fs::create_dir(&binary_dir).unwrap();
    fs::write(dir.0.join("portable.flag"), []).unwrap();
    fs::write(
        installed.join(slipstream_protocol::CONTROL_TOKEN_FILE),
        "0".repeat(64),
    )
    .unwrap();
    let binary = binary_dir.join("slipstream-mcp.exe");
    fs::copy(env!("CARGO_BIN_EXE_slipstream-mcp"), &binary).unwrap();

    let result = Command::new(binary)
        .env("LOCALAPPDATA", installed.parent().unwrap())
        .arg("devices")
        .output()
        .unwrap();

    assert_eq!(result.status.code(), Some(1));
    assert!(result.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&result.stderr).trim(),
        "SlipStream daemon token is unavailable"
    );
}
