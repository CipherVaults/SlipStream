use slipstream_native_host::{pipe::PipeClient, token::SessionToken};
use slipstream_protocol::{
    control_pipe_name, ControlAdminReply, ControlAdminRequest, NativeBridgeRequest,
    NativeBridgeResponse, CONTROL_TOKEN_FILE,
};
use std::{
    ffi::OsString,
    io,
    os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

/// Ask the authenticated control server from this installation to quit and retain its process handle.
pub async fn request_shutdown(
    native_pipe: &str,
    data_dir: &Path,
    exe: &Path,
) -> io::Result<OwnedHandle> {
    let token = SessionToken::read(&data_dir.join(CONTROL_TOKEN_FILE))?;
    let client =
        PipeClient::connect(&control_pipe_name(native_pipe), &token, "desktop-shutdown").await?;
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            client.server_process_id()?,
        )
    };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let process = unsafe { OwnedHandle::from_raw_handle(handle) };
    let mut image = vec![0; 32_768];
    let mut length = image.len() as u32;
    if unsafe {
        QueryFullProcessImageNameW(process.as_raw_handle(), 0, image.as_mut_ptr(), &mut length)
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let server_exe = OsString::from_wide(&image[..length as usize]);
    if std::fs::canonicalize(server_exe)? != std::fs::canonicalize(exe)? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "The control server belongs to another SlipStream installation",
        ));
    }
    let (_, reply) = client
        .request(&NativeBridgeRequest::ControlAdmin {
            request: ControlAdminRequest::Shutdown,
        })
        .await?;
    if !matches!(
        reply,
        NativeBridgeResponse::ControlAdmin {
            reply: ControlAdminReply::ShutdownAccepted
        }
    ) {
        return Err(io::Error::other(
            "SlipStream did not accept the shutdown request",
        ));
    }
    Ok(process)
}
