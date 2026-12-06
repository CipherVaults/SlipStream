#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use slipstream_desktop_lib::{
    desktop_version, local_picker_pipe_name, set_initial_picker_source, set_start_minimized, shell,
    shutdown::request_shutdown, DaemonOptions, LOCAL_PICKER_TOKEN_FILE,
};
use slipstream_native_host::{pipe::PipeClient, security::default_pipe_name, token::SessionToken};
use slipstream_protocol::{NativeBridgeRequest, NativeBridgeResponse};
use std::{
    ffi::OsStr,
    io,
    os::windows::io::AsRawHandle,
    path::Path,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::WAIT_OBJECT_0,
    System::Threading::{GetExitCodeProcess, WaitForSingleObject},
};

const HANDOFF_ATTEMPT: Duration = Duration::from_millis(250);
const HANDOFF_STARTUP: Duration = Duration::from_millis(2_500);
const HANDOFF_BACKOFF: Duration = Duration::from_millis(50);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);

fn main() {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.as_slice() == [OsStr::new("--shutdown")] {
        std::process::exit(if shutdown_running_instance().is_ok() {
            0
        } else {
            1
        });
    }
    if args
        .iter()
        .filter_map(|arg| arg.to_str())
        .any(is_version_flag)
    {
        #[cfg(all(windows, not(debug_assertions)))]
        {
            use windows_sys::Win32::System::Console::{
                AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_OUTPUT_HANDLE,
            };
            // GUI-subsystem launches may need the caller's console. Preserve redirected stdout.
            unsafe {
                if GetStdHandle(STD_OUTPUT_HANDLE).is_null() {
                    AttachConsole(ATTACH_PARENT_PROCESS);
                }
            }
        }
        println!("SlipStream {}", desktop_version());
        return;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let demo_mode = args.iter().any(|arg| arg == "--demo");
    set_start_minimized(args.iter().any(|arg| arg == "--minimized"));
    let source = (!demo_mode)
        .then(|| {
            args.iter()
                .filter_map(|arg| arg.to_str())
                .find_map(picker_source)
        })
        .flatten();
    if let Some(source) = source.as_deref() {
        if handoff_picker(source, false) {
            return;
        }
    }
    set_initial_picker_source(source.clone());
    let options = DaemonOptions {
        allow_power_actions: true,
        ..DaemonOptions::default()
    };
    if let Err(err) = shell::run_app_with_options(demo_mode, options) {
        // Another launch may have claimed the pipe while this one was starting.
        if source
            .as_deref()
            .is_some_and(|source| handoff_picker(source, true))
        {
            return;
        }
        tracing::error!(error = %err, "SlipStream exited with an error");
        std::process::exit(1);
    }
}

fn shutdown_running_instance() -> io::Result<()> {
    let started = Instant::now();
    let pipe_name = default_pipe_name()?;
    let exe = std::env::current_exe()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let process = runtime.block_on(async {
        tokio::time::timeout(
            SHUTDOWN_TIMEOUT,
            request_shutdown(&pipe_name, &shell::default_data_dir(), &exe),
        )
        .await?
    })?;
    let millis = SHUTDOWN_TIMEOUT
        .saturating_sub(started.elapsed())
        .as_millis() as u32;
    let mut exit_code = 1;
    // The client holds the verified server process handle across the exit wait.
    if unsafe { WaitForSingleObject(process.as_raw_handle(), millis) } != WAIT_OBJECT_0
        || unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut exit_code) } == 0
        || exit_code != 0
    {
        return Err(io::Error::other(
            "SlipStream did not shut down cleanly in time",
        ));
    }
    Ok(())
}

fn is_magnet_source(source: &str) -> bool {
    source
        .split_once(':')
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("magnet"))
}

fn is_version_flag(arg: &str) -> bool {
    matches!(arg, "--version" | "-V")
}

fn picker_source(arg: &str) -> Option<String> {
    let source = arg.trim();
    if source == "--minimized" || is_version_flag(source) {
        return None;
    }
    if is_magnet_source(source) {
        return Some(source.to_owned());
    }
    let path = Path::new(source);
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("torrent"))
    {
        return None;
    }
    // The running instance can have a different working directory.
    std::path::absolute(path)
        .ok()?
        .into_os_string()
        .into_string()
        .ok()
}

fn handoff_picker(source: &str, retry: bool) -> bool {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    runtime.block_on(async {
        let Ok(pipe_name) = default_pipe_name() else {
            return false;
        };
        let pipe_name = local_picker_pipe_name(&pipe_name);
        let token_path = shell::default_data_dir().join(LOCAL_PICKER_TOKEN_FILE);
        let request = NativeBridgeRequest::OpenDesktopWindow {
            open_picker_url: Some(source.to_owned()),
            headers: Default::default(),
        };
        tokio::time::timeout(HANDOFF_STARTUP, async {
            loop {
                if let Ok(token) = SessionToken::read(&token_path) {
                    let connect = PipeClient::connect(&pipe_name, &token, "cli-handoff");
                    if let Ok(Ok(client)) = tokio::time::timeout(HANDOFF_ATTEMPT, connect).await {
                        return matches!(
                            client.request(&request).await,
                            Ok((_, NativeBridgeResponse::Ack { ok: true, .. }))
                        );
                    }
                }
                if !retry {
                    return false;
                }
                tokio::time::sleep(HANDOFF_BACKOFF).await;
            }
        })
        .await
        .unwrap_or(false)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_flags_stay_out_of_torrent_picker_sources() {
        for flag in ["--version", "-V"] {
            assert!(is_version_flag(flag));
            assert_eq!(picker_source(flag), None);
        }
        assert!(!is_version_flag("-v"));
    }

    #[test]
    fn minimized_flag_stays_out_of_torrent_picker_sources() {
        assert_eq!(picker_source("--minimized"), None);
        let magnet = "magnet:?xt=urn:btih:abababababababababababababababababababab";
        assert_eq!(
            ["--minimized", magnet]
                .into_iter()
                .find_map(picker_source)
                .as_deref(),
            Some(magnet)
        );
        let local = ["--minimized", "example.TORRENT"]
            .into_iter()
            .find_map(picker_source)
            .unwrap();
        assert!(Path::new(&local).is_absolute());
        assert!(Path::new(&local).ends_with("example.TORRENT"));
        set_start_minimized(true);
        assert!(slipstream_desktop_lib::start_minimized());
        set_start_minimized(false);
        assert!(!slipstream_desktop_lib::start_minimized());
    }
}
