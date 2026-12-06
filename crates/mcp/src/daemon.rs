use crate::McpBackend;
use slipstream_protocol::{ControlAdminReply, ControlAdminRequest, ControlReply, ControlRequest};

#[derive(Default)]
pub struct DaemonBackend {
    #[cfg(windows)]
    endpoint: Option<(String, std::path::PathBuf)>,
}

impl DaemonBackend {
    #[cfg(windows)]
    pub fn with_endpoint(pipe: String, token_path: std::path::PathBuf) -> Self {
        Self {
            endpoint: Some((pipe, token_path)),
        }
    }

    pub async fn administer(
        &self,
        request: ControlAdminRequest,
    ) -> Result<ControlAdminReply, String> {
        #[cfg(windows)]
        {
            use slipstream_protocol::{NativeBridgeRequest, NativeBridgeResponse};
            match self
                .exchange(
                    "slipstream-local-admin",
                    NativeBridgeRequest::ControlAdmin { request },
                )
                .await?
            {
                NativeBridgeResponse::ControlAdmin { reply } => Ok(reply),
                _ => Err("Unexpected response from the SlipStream daemon".into()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = request;
            Err("SlipStream daemon IPC is available on Windows".into())
        }
    }

    #[cfg(windows)]
    async fn exchange(
        &self,
        client_id: &str,
        request: slipstream_protocol::NativeBridgeRequest,
    ) -> Result<slipstream_protocol::NativeBridgeResponse, String> {
        use slipstream_native_host::{
            pipe::PipeClient,
            security::default_pipe_name,
            token::{default_token_path, SessionToken},
        };
        use slipstream_protocol::{control_pipe_name, NativeBridgeResponse, CONTROL_TOKEN_FILE};

        let fallback;
        let (pipe, token_path) = match &self.endpoint {
            Some(endpoint) => endpoint,
            None => {
                fallback = (
                    control_pipe_name(
                        &default_pipe_name().map_err(|_| "Local pipe is unavailable")?,
                    ),
                    default_token_path()
                        .map_err(|_| "Local data directory is unavailable")?
                        .with_file_name(CONTROL_TOKEN_FILE),
                );
                &fallback
            }
        };
        let token =
            SessionToken::read(token_path).map_err(|_| "SlipStream daemon token is unavailable")?;
        let client = PipeClient::connect(pipe, &token, client_id)
            .await
            .map_err(|_| "Could not connect to the SlipStream daemon")?;
        let (_, reply) = client
            .request(&request)
            .await
            .map_err(|_| "The SlipStream daemon did not respond")?;
        match reply {
            NativeBridgeResponse::Error { message, .. } => Err(message),
            reply => Ok(reply),
        }
    }
}

impl McpBackend for DaemonBackend {
    async fn request(&self, request: ControlRequest) -> Result<ControlReply, String> {
        #[cfg(windows)]
        {
            use slipstream_protocol::{NativeBridgeRequest, NativeBridgeResponse};
            match self
                .exchange("slipstream-mcp", NativeBridgeRequest::Control { request })
                .await?
            {
                NativeBridgeResponse::Control { reply } => Ok(reply),
                _ => Err("Unexpected response from the SlipStream daemon".into()),
            }
        }
        #[cfg(not(windows))]
        {
            let _ = request;
            Err("SlipStream daemon IPC is available on Windows".into())
        }
    }
}
