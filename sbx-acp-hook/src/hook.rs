use std::io;
use std::path::Path;

use bifrostlink::{
    AddLinkError, Rpc, Rtt,
    hello::{self, HelloError},
};
use bifrostlink_ports::unix_socket::from_socket;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;

use crate::auth::ClientAuth;
use crate::protocol::{self, Address, Link, hook};

#[derive(Debug, Error)]
pub enum HookError {
    #[error("failed reading stdin: {0}")]
    Stdin(#[source] io::Error),
    #[error("failed connecting to {path}: {source}")]
    Connect {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("handshake failed: {0}")]
    Hello(#[from] HelloError),
    #[error("link setup failed: {0}")]
    Link(#[from] AddLinkError<Address>),
    #[error("hook call failed: {0}")]
    Call(#[from] protocol::Error),
    #[error("host disconnected before answering")]
    Disconnected,
    #[error("failed writing stdout: {0}")]
    Stdout(#[source] io::Error),
}

pub async fn run_hook<R, W>(
    socket: &Path,
    auth: &ClientAuth,
    mut stdin: R,
    mut stdout: W,
) -> Result<(), HookError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut payload = Vec::new();
    stdin
        .read_to_end(&mut payload)
        .await
        .map_err(HookError::Stdin)?;

    let stream = UnixStream::connect(socket)
        .await
        .map_err(|source| HookError::Connect {
            path: socket.display().to_string(),
            source,
        })?;
    let link = hello::connect::<Address>(from_socket(stream), &auth.methods(), None).await?;
    let rpc = Rpc::<Link>::new(*link.me());
    let gone = protocol::unreachable(rpc.reachability(), Address::Host);
    rpc.add_link(link, Rtt(0))?;

    let client = hook::Client::new(rpc.remote(Address::Host));
    let response = tokio::select! {
        res = client.invoke(payload) => res?,
        () = gone => return Err(HookError::Disconnected),
    };

    stdout
        .write_all(&response)
        .await
        .map_err(HookError::Stdout)?;
    stdout.flush().await.map_err(HookError::Stdout)?;
    Ok(())
}
