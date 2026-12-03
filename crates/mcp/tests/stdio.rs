use serde_json::{json, Value};
use slipstream_mcp::{serve, McpBackend};
use slipstream_protocol::{
    ControlDownload, ControlReply, ControlRequest, ControlStats, TransferStatus,
    MAX_NATIVE_MESSAGE_BYTES,
};
use std::{collections::BTreeMap, sync::Mutex};

#[derive(Default)]
struct MemoryBackend(Mutex<BTreeMap<String, ControlDownload>>);

impl McpBackend for MemoryBackend {
    async fn request(&self, request: ControlRequest) -> Result<ControlReply, String> {
        let mut downloads = self.0.lock().unwrap();
        match request {
            ControlRequest::List => Ok(ControlReply::Downloads(
                downloads.values().cloned().collect(),
            )),
            ControlRequest::Stats => Ok(ControlReply::Stats(ControlStats {
                active: downloads
                    .values()
                    .filter(|row| row.status == TransferStatus::Active)
                    .count(),
                waiting: downloads
                    .values()
                    .filter(|row| row.status == TransferStatus::Paused)
                    .count(),
                ..Default::default()
            })),
            ControlRequest::Add {
                urls,
                filename,
                start_paused,
            } => {
                assert_eq!(urls, ["https://example.org/file.bin"]);
                assert!(filename.is_none());
                assert!(!start_paused);
                let id = String::from("test-download");
                downloads.insert(
                    id.clone(),
                    ControlDownload {
                        id: id.clone(),
                        status: TransferStatus::Active,
                        filename: "file.bin".into(),
                        total_bytes: Some(12),
                        downloaded_bytes: 0,
                        download_speed_bps: 0,
                        upload_speed_bps: 0,
                    },
                );
                Ok(ControlReply::Created(id))
            }
            ControlRequest::Pause { id } => {
                downloads.get_mut(&id).ok_or("Download not found")?.status = TransferStatus::Paused;
                Ok(ControlReply::Ack)
            }
            ControlRequest::Resume { id } => {
                downloads.get_mut(&id).ok_or("Download not found")?.status = TransferStatus::Active;
                Ok(ControlReply::Ack)
            }
            ControlRequest::Remove { id } => {
                downloads.remove(&id).ok_or("Download not found")?;
                Ok(ControlReply::Ack)
            }
            ControlRequest::SpeedLimit { .. } => panic!("not an MCP tool"),
        }
    }
}

fn request(id: i32, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

fn call(id: i32, tool: &str, arguments: Value) -> Value {
    request(id, "tools/call", json!({"name":tool,"arguments":arguments}))
}

fn parse_lines(output: &[u8]) -> Vec<Value> {
    assert!(output.ends_with(b"\n"));
    std::str::from_utf8(output)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn stdio_initialization_lists_and_calls_every_tool() {
    let id = "test-download";
    let messages = [
        request(
            1,
            "initialize",
            json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}),
        ),
        request(2, "tools/list", json!({})),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        request(3, "tools/list", json!({})),
        call(
            4,
            "add_download",
            json!({"url":"https://example.org/file.bin"}),
        ),
        call(5, "list_downloads", json!({})),
        call(6, "pause_download", json!({"id":id})),
        call(7, "get_stats", json!({})),
        call(8, "resume_download", json!({"id":id})),
        call(9, "get_stats", json!({})),
        call(10, "remove_download", json!({"id":id})),
        call(11, "list_downloads", json!({})),
        call(12, "pause_download", json!({"id":id})),
        call(
            13,
            "add_download",
            json!({"url":"http://localhost./private"}),
        ),
        call(14, "remove_download", json!({"id":id,"delete_files":true})),
        json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"add_download","arguments":{"url":"https://example.org/file.bin"}}}),
        call(15, "list_downloads", json!({})),
    ];
    let input = messages
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n";
    let mut output = Vec::new();
    serve(input.as_bytes(), &mut output, &MemoryBackend::default())
        .await
        .unwrap();
    let replies = parse_lines(&output);
    assert_eq!(replies.len(), 15);
    for (index, reply) in replies.iter().enumerate() {
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], index + 1);
    }
    let reply = |id: usize| &replies[id - 1];
    assert_eq!(reply(1)["result"]["protocolVersion"], "2025-06-18");
    assert!(reply(1)["result"]["capabilities"]["tools"].is_object());
    assert_eq!(reply(2)["error"]["code"], -32002);
    let listed: Vec<_> = reply(3)["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [
            "list_downloads",
            "add_download",
            "pause_download",
            "resume_download",
            "remove_download",
            "get_stats"
        ]
    );
    assert_eq!(reply(4)["result"]["structuredContent"]["id"], id);
    assert_eq!(
        reply(5)["result"]["structuredContent"]["downloads"][0]["status"],
        "active"
    );
    assert_eq!(reply(6)["result"]["structuredContent"]["ok"], true);
    assert_eq!(reply(7)["result"]["structuredContent"]["waiting"], 1);
    assert_eq!(reply(8)["result"]["structuredContent"]["ok"], true);
    assert_eq!(reply(9)["result"]["structuredContent"]["active"], 1);
    assert_eq!(reply(10)["result"]["structuredContent"]["ok"], true);
    for id in [11, 15] {
        assert_eq!(
            reply(id)["result"]["structuredContent"]["downloads"],
            json!([])
        );
    }
    assert_eq!(reply(12)["result"]["isError"], true);
    assert_eq!(reply(13)["error"]["code"], -32602);
    assert_eq!(reply(14)["error"]["code"], -32602);
}

#[tokio::test]
async fn stdio_recovers_after_malformed_and_oversized_lines() {
    let mut input = vec![b'x'; MAX_NATIVE_MESSAGE_BYTES + 1];
    input.extend_from_slice(b"\n{not json}\n");
    input.extend_from_slice(request(1, "ping", json!({})).to_string().as_bytes());
    let mut output = Vec::new();
    let reader = tokio::io::BufReader::with_capacity(1024, input.as_slice());
    serve(reader, &mut output, &MemoryBackend::default())
        .await
        .unwrap();
    let replies = parse_lines(&output);
    assert_eq!(replies.len(), 3);
    assert_eq!(replies[0]["error"]["code"], -32700);
    assert_eq!(replies[1]["error"]["code"], -32700);
    assert_eq!(replies[2]["result"], json!({}));
}

#[test]
fn executable_uses_clean_newline_delimited_stdout() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut child = Command::new(env!("CARGO_BIN_EXE_slipstream-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(
        input,
        "{}",
        request(1, "initialize", json!({"protocolVersion":"2025-11-25"}))
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(input, "{}", request(2, "tools/list", json!({}))).unwrap();
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let replies = parse_lines(&output.stdout);
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "slipstream-mcp");
    assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 6);
}
