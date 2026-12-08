//! Profile-local transport. The service decides which requests a peer may perform.

#[cfg(unix)]
#[path = "governance_ipc/unix.rs"]
mod native;
#[cfg(windows)]
#[path = "governance_ipc/windows.rs"]
mod native;

#[cfg(test)]
mod tests;

use std::fmt;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use reliquary_governance::ProfileId;
use serde::{Serialize, de::DeserializeOwned};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::runtime::{Builder, Runtime};
use zeroize::Zeroizing;

const MAX_FRAME: usize = 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const RECEIVED: u8 = 1;

/// A failure while exchanging messages over the profile-local service transport.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GovernanceIpcError {
    /// The configured profile directory or control address is invalid.
    Endpoint,
    /// The local peer is unavailable or refused by the operating system.
    Unavailable,
    /// The peer disconnected or the exchange exceeded its deadline.
    Connection,
    /// A frame is empty or larger than the transport limit.
    FrameSize,
    /// A frame could not be serialized or decoded.
    Payload,
}

impl fmt::Display for GovernanceIpcError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str(match self {
            Self::Endpoint => "invalid local governance service endpoint",
            Self::Unavailable => "local governance service is unavailable",
            Self::Connection => "local governance service exchange failed",
            Self::FrameSize => "invalid local governance service frame size",
            Self::Payload => "invalid local governance service message",
        })
    }
}

impl std::error::Error for GovernanceIpcError {}

type Result<T> = std::result::Result<T, GovernanceIpcError>;

/// The operating-system-protected control address for a configured local profile.
#[derive(Clone)]
pub struct GovernanceIpcEndpoint(native::Address);

impl GovernanceIpcEndpoint {
    /// Derive the address from an existing profile directory and its expected profile ID.
    pub fn for_profile(profile_dir: &Path, profile: ProfileId) -> Result<Self> {
        let directory = profile_dir
            .canonicalize()
            .map_err(|_| GovernanceIpcError::Endpoint)?;
        native::Address::for_profile(&directory, profile)
            .map(Self)
            .map_err(|_| GovernanceIpcError::Endpoint)
    }

    /// Exchange one bounded request and response with the local service.
    ///
    /// Call from a synchronous thread. An async host can use its blocking executor.
    pub fn call<Request: Serialize, Response: DeserializeOwned>(
        &self,
        request: &Request,
    ) -> Result<Response> {
        let request = encode(request)?;
        let runtime = client_runtime()?;
        runtime.block_on(async {
            let mut stream = timed(IO_TIMEOUT, async {
                native::connect(&self.0)
                    .await
                    .map_err(|_| GovernanceIpcError::Unavailable)
            })
            .await?;
            timed(IO_TIMEOUT, write_frame(&mut stream, &request)).await?;
            let response = timed(REPLY_TIMEOUT, read_frame(&mut stream)).await?;
            timed(IO_TIMEOUT, async {
                stream
                    .write_u8(RECEIVED)
                    .await
                    .map_err(|_| GovernanceIpcError::Connection)
            })
            .await?;
            Ok(response)
        })
    }
}

pub(crate) struct GovernanceIpcListener {
    native: native::Listener,
    runtime: Arc<Runtime>,
}

impl GovernanceIpcListener {
    pub(crate) fn bind(endpoint: &GovernanceIpcEndpoint) -> Result<Self> {
        let runtime = Arc::new(runtime()?);
        let native = {
            let _context = runtime.enter();
            native::Listener::bind(&endpoint.0).map_err(|_| GovernanceIpcError::Unavailable)?
        };
        Ok(Self { native, runtime })
    }

    pub(crate) fn accept(&mut self) -> Result<GovernanceIpcConnection> {
        let stream = self
            .runtime
            .block_on(self.native.accept())
            .map_err(|_| GovernanceIpcError::Connection)?;
        Ok(GovernanceIpcConnection {
            stream,
            runtime: Arc::clone(&self.runtime),
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn serve_one<Request: DeserializeOwned, Response: Serialize>(
        &mut self,
        handler: impl FnOnce(Request) -> Response,
    ) -> Result<()> {
        let mut connection = self.accept()?;
        let request = connection.receive()?;
        connection.reply(&handler(request))
    }
}

pub(crate) struct GovernanceIpcConnection {
    stream: native::ServerStream,
    runtime: Arc<Runtime>,
}

impl GovernanceIpcConnection {
    pub(crate) fn receive<Request: DeserializeOwned>(&mut self) -> Result<Request> {
        self.runtime
            .block_on(timed(IO_TIMEOUT, read_frame(&mut self.stream)))
    }

    pub(crate) fn reply<Response: Serialize>(mut self, response: &Response) -> Result<()> {
        let response = encode(response)?;
        self.runtime.block_on(timed(IO_TIMEOUT, async {
            write_frame(&mut self.stream, &response).await?;
            // Wait for the complete reply to reach the client before closing the pipe.
            match self.stream.read_u8().await {
                Ok(RECEIVED) => Ok(()),
                _ => Err(GovernanceIpcError::Connection),
            }
        }))
    }
}

fn client_runtime() -> Result<Runtime> {
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| GovernanceIpcError::Unavailable)
}

fn runtime() -> Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(1)
        .enable_io()
        .enable_time()
        .build()
        .map_err(|_| GovernanceIpcError::Unavailable)
}

async fn timed<T>(timeout: Duration, operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(timeout, operation)
        .await
        .map_err(|_| GovernanceIpcError::Connection)?
}

fn encode(value: &impl Serialize) -> Result<Zeroizing<Vec<u8>>> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| GovernanceIpcError::Payload)?);
    frame_size(bytes.len())?;
    Ok(bytes)
}

fn frame_size(size: usize) -> Result<()> {
    if size == 0 || size > MAX_FRAME {
        return Err(GovernanceIpcError::FrameSize);
    }
    Ok(())
}

async fn write_frame(stream: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
    stream
        .write_u32_le(bytes.len() as u32)
        .await
        .map_err(|_| GovernanceIpcError::Connection)?;
    stream
        .write_all(bytes)
        .await
        .map_err(|_| GovernanceIpcError::Connection)
}

async fn read_frame<T: DeserializeOwned>(stream: &mut (impl AsyncRead + Unpin)) -> Result<T> {
    let size = stream
        .read_u32_le()
        .await
        .map_err(|_| GovernanceIpcError::Connection)? as usize;
    frame_size(size)?;
    let mut bytes = Zeroizing::new(vec![0; size]);
    stream
        .read_exact(&mut bytes)
        .await
        .map_err(|_| GovernanceIpcError::Connection)?;
    serde_json::from_slice(&bytes).map_err(|_| GovernanceIpcError::Payload)
}
