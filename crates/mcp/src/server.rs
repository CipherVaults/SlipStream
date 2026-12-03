use serde_json::{json, Value};
use slipstream_protocol::{
    validate_public_http_url, ControlReply, ControlRequest, MAX_NATIVE_MESSAGE_BYTES,
};
use std::{future::Future, io};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

pub trait McpBackend: Send + Sync {
    fn request(
        &self,
        request: ControlRequest,
    ) -> impl Future<Output = Result<ControlReply, String>> + Send;
}

const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

#[derive(Default, PartialEq, Eq)]
enum State {
    #[default]
    New,
    AwaitingInitialized,
    Ready,
}

/// Run one MCP connection with one UTF-8 JSON-RPC message per line.
pub async fn serve(
    mut input: impl AsyncBufRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
    backend: &impl McpBackend,
) -> io::Result<()> {
    let mut state = State::default();
    let mut line = Vec::new();
    loop {
        let (present, oversized) = read_line(&mut input, &mut line).await?;
        if !present {
            return Ok(());
        }
        let response = if oversized {
            Some(error(Value::Null, -32700, "Message exceeds framing limit"))
        } else {
            match serde_json::from_slice(&line) {
                Ok(request) => dispatch(request, &mut state, backend).await,
                Err(_) => Some(error(Value::Null, -32700, "Parse error")),
            }
        };
        if let Some(response) = response {
            let mut wire = serde_json::to_vec(&response)?;
            wire.push(b'\n');
            output.write_all(&wire).await?;
            output.flush().await?;
        }
        line.clear();
    }
}

async fn read_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    line: &mut Vec<u8>,
) -> io::Result<(bool, bool)> {
    let mut oversized = false;
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return Ok((oversized || !line.is_empty(), oversized));
        }
        let end = buffer.iter().position(|byte| *byte == b'\n');
        let length = end.unwrap_or(buffer.len());
        oversized |= line.len() + length > MAX_NATIVE_MESSAGE_BYTES;
        if !oversized {
            line.extend_from_slice(&buffer[..length]);
        }
        reader.consume(length + usize::from(end.is_some()));
        if end.is_some() {
            return Ok((true, oversized));
        }
    }
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

async fn dispatch(request: Value, state: &mut State, backend: &impl McpBackend) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request["method"].as_str();
    if request["jsonrpc"] != "2.0"
        || method.is_none()
        || id
            .as_ref()
            .is_some_and(|id| !(id.is_string() || id.is_number()))
    {
        return Some(error(Value::Null, -32600, "Invalid request"));
    }
    let params = &request["params"];
    let Some(id) = id else {
        if method == Some("notifications/initialized") && *state == State::AwaitingInitialized {
            *state = State::Ready;
        }
        return None;
    };
    let result = match method? {
        "initialize" if *state == State::New => {
            let Some(version) = params["protocolVersion"].as_str() else {
                return Some(error(id, -32602, "Missing protocol version"));
            };
            *state = State::AwaitingInitialized;
            let version = PROTOCOL_VERSIONS
                .iter()
                .find(|candidate| **candidate == version)
                .copied()
                .unwrap_or(PROTOCOL_VERSIONS[0]);
            json!({
                "protocolVersion": version,
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "slipstream-mcp", "version": env!("CARGO_PKG_VERSION")}
            })
        }
        "ping" => json!({}),
        "tools/list" | "tools/call" if *state != State::Ready => {
            return Some(error(id, -32002, "Server is not initialized"));
        }
        "tools/list" => json!({"tools": tools()}),
        "tools/call" => {
            let Some(request) = call_request(params) else {
                return Some(error(id, -32602, "Unknown tool or invalid arguments"));
            };
            match backend.request(request).await {
                Ok(reply) => {
                    let value = match reply {
                        ControlReply::Downloads(downloads) => json!({"downloads": downloads}),
                        ControlReply::Stats(stats) => json!(stats),
                        ControlReply::Created(id) => json!({"id": id}),
                        ControlReply::Ack => json!({"ok": true}),
                    };
                    json!({"content": [{"type":"text","text":value.to_string()}], "structuredContent":value})
                }
                Err(message) => json!({"isError":true,"content":[{"type":"text","text":message}]}),
            }
        }
        "initialize" => return Some(error(id, -32600, "Server is already initialized")),
        _ => return Some(error(id, -32601, "Method not found")),
    };
    Some(json!({"jsonrpc":"2.0","id":id,"result":result}))
}

fn tools() -> Vec<Value> {
    [
        ("list_downloads", "List downloads and their transfer status", ""),
        ("add_download", "Add an HTTP or HTTPS download", "url"),
        ("pause_download", "Pause a download by ID", "id"),
        ("resume_download", "Resume a download by ID", "id"),
        ("remove_download", "Remove a download from SlipStream and keep its files", "id"),
        ("get_stats", "Get aggregate transfer counts and speeds", ""),
    ]
    .into_iter()
    .map(|(name, description, argument)| {
        let (properties, required) = if argument.is_empty() {
            (json!({}), json!([]))
        } else {
            (json!({ (argument): {"type":"string","minLength":1} }), json!([argument]))
        };
        json!({
            "name":name,"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}
        })
    })
    .collect()
}

fn call_request(params: &Value) -> Option<ControlRequest> {
    use ControlRequest::*;
    let name = params["name"].as_str()?;
    let args = match params.get("arguments") {
        Some(value) => Some(value.as_object()?),
        None => None,
    };
    let argument = |key| {
        let args = args.filter(|args| args.len() == 1)?;
        let value = args.get(key)?.as_str()?;
        (!value.is_empty()).then_some(value.to_owned())
    };
    match name {
        "list_downloads" if args.is_none_or(|args| args.is_empty()) => Some(List),
        "get_stats" if args.is_none_or(|args| args.is_empty()) => Some(Stats),
        "add_download" => {
            let url = argument("url")?;
            validate_public_http_url(&url).ok()?;
            Some(Add {
                urls: vec![url],
                filename: None,
                start_paused: false,
            })
        }
        "pause_download" => Some(Pause {
            id: argument("id")?,
        }),
        "resume_download" => Some(Resume {
            id: argument("id")?,
        }),
        "remove_download" => Some(Remove {
            id: argument("id")?,
        }),
        _ => None,
    }
}
