use slipstream_mcp::{serve, DaemonBackend};
use slipstream_protocol::{ControlAdminReply, ControlAdminRequest};
use tokio::io::{stdin, stdout, BufReader};

#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let backend = DaemonBackend::default();
    if args.is_empty() {
        return serve(BufReader::new(stdin()), stdout(), &backend).await;
    }

    match local_command(&backend, &args).await {
        Ok(()) => Ok(()),
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(1);
        }
    }
}

async fn local_command(backend: &DaemonBackend, args: &[std::ffi::OsString]) -> Result<(), String> {
    let request = match args {
        [command] if command == "pair" => ControlAdminRequest::BeginPairing,
        [command] if command == "devices" => ControlAdminRequest::ListDevices,
        [command] if command == "revoke" => {
            return Err("Usage: slipstream-mcp revoke <device-id>".into())
        }
        [command, device] if command == "revoke" => ControlAdminRequest::RevokeDevice {
            device_id: device.to_str().ok_or("Invalid device ID")?.into(),
        },
        [command] if command == "aria2-secret" => ControlAdminRequest::RotateAria2Secret,
        _ => {
            return Err(
                "Usage: slipstream-mcp [pair | devices | revoke <device-id> | aria2-secret]".into(),
            )
        }
    };
    match backend.administer(request).await? {
        ControlAdminReply::PairingCode(code) | ControlAdminReply::Aria2Secret(code) => {
            println!("{code}")
        }
        ControlAdminReply::Devices(devices) => {
            for device in devices {
                println!("{device}");
            }
        }
        ControlAdminReply::Revoked(true) => println!("Device revoked"),
        ControlAdminReply::Revoked(false) => return Err("Device not found".into()),
        ControlAdminReply::ShutdownAccepted => {
            return Err("Unexpected shutdown acknowledgement for MCP command".into())
        }
    }
    Ok(())
}
