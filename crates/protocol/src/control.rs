//! Narrow wire types for the local automation pipe and control interfaces.

use crate::{TransferSnapshot, TransferStatus};
use serde::{Deserialize, Serialize};

pub const CONTROL_TOKEN_FILE: &str = "control.token";

pub fn control_pipe_name(native_pipe_name: &str) -> String {
    format!("{native_pipe_name}.control")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ControlRequest {
    List,
    Stats,
    Add {
        urls: Vec<String>,
        filename: Option<String>,
        start_paused: bool,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    Remove {
        id: String,
    },
    SpeedLimit {
        bytes_per_second: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ControlReply {
    Downloads(Vec<ControlDownload>),
    Stats(ControlStats),
    Created(String),
    Ack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case")]
pub enum ControlAdminRequest {
    Shutdown,
    BeginPairing,
    ListDevices,
    RevokeDevice { device_id: String },
    RotateAria2Secret,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ControlAdminReply {
    ShutdownAccepted,
    PairingCode(String),
    Devices(Vec<String>),
    Revoked(bool),
    Aria2Secret(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlDownload {
    pub id: String,
    pub status: TransferStatus,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
}

impl From<&TransferSnapshot> for ControlDownload {
    fn from(transfer: &TransferSnapshot) -> Self {
        Self {
            id: transfer.id.clone(),
            status: transfer.status,
            filename: transfer.filename.clone(),
            total_bytes: transfer.total_bytes,
            downloaded_bytes: transfer.downloaded_bytes,
            download_speed_bps: transfer.download_speed_bps,
            upload_speed_bps: transfer.upload_speed_bps,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlStats {
    pub download_speed_bps: u64,
    pub upload_speed_bps: u64,
    pub active: usize,
    pub waiting: usize,
    pub stopped: usize,
    pub speed_limit_bps: Option<u64>,
}

pub fn aria_status(status: TransferStatus) -> &'static str {
    use TransferStatus::*;
    match status {
        Probing | Active | Remuxing | Seeding => "active",
        Queued => "waiting",
        Paused => "paused",
        Completed => "complete",
        Failed => "error",
        Canceled => "removed",
    }
}
