use std::io;
use std::path::Path;

use bifrostlink::{
    AddLinkError, Rpc, Rtt,
    hello::{self, HelloError},
};
use bifrostlink_ports::unix_socket::from_socket;
use bytes::BytesMut;
use futures_util::{SinkExt, StreamExt};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio_util::codec::{Decoder, FramedRead, FramedWrite, LinesCodec, LinesCodecError};

use crate::auth::ClientAuth;
use crate::protocol::{self, Address, Link, relay};

pub const MAX_LINE_LEN: usize = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RelayError {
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
    #[error("failed opening relay pipe: {0}")]
    Open(#[from] protocol::Error),
    #[error("failed connecting relay pipe: {0}")]
    PipeConnect(#[source] io::Error),
    #[error("host disconnected")]
    Disconnected,
    #[error("stdin read failed: {0}")]
    Stdin(#[source] LinesCodecError),
    #[error("stdout write failed: {0}")]
    Stdout(#[source] LinesCodecError),
    #[error("pipe read failed: {0}")]
    PipeRead(#[source] LinesCodecError),
    #[error("pipe write failed: {0}")]
    PipeWrite(#[source] LinesCodecError),
}

struct TerminatedLines(LinesCodec);

impl Decoder for TerminatedLines {
    type Item = String;
    type Error = LinesCodecError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<String>, Self::Error> {
        self.0.decode(src)
    }

    fn decode_eof(&mut self, src: &mut BytesMut) -> Result<Option<String>, Self::Error> {
        let line = self.0.decode(src)?;
        if line.is_none() {
            src.clear();
        }
        Ok(line)
    }
}

pub async fn run_relay<R, W>(
    socket: &Path,
    auth: &ClientAuth,
    stdin: R,
    stdout: W,
) -> Result<(), RelayError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    run_relay_with_max_line_len(socket, auth, stdin, stdout, MAX_LINE_LEN).await
}

pub async fn run_relay_with_max_line_len<R, W>(
    socket: &Path,
    auth: &ClientAuth,
    stdin: R,
    stdout: W,
    max_line_len: usize,
) -> Result<(), RelayError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|source| RelayError::Connect {
            path: socket.display().to_string(),
            source,
        })?;
    let link = hello::connect::<Address>(from_socket(stream), &auth.methods(), None).await?;
    let rpc = Rpc::<Link>::new(*link.me());
    let gone = protocol::unreachable(rpc.reachability(), Address::Host);
    rpc.add_link(link, Rtt(0))?;

    tokio::pin!(gone);
    let client = relay::Client::new(rpc.remote(Address::Host));
    let pipe = tokio::select! {
        res = client.open() => res?,
        () = &mut gone => return Err(RelayError::Disconnected),
    };
    let pipe_stream = tokio::select! {
        res = pipe.connect() => res.map_err(RelayError::PipeConnect)?,
        () = &mut gone => return Err(RelayError::Disconnected),
    };
    let (pipe_rx, pipe_tx) = tokio::io::split(pipe_stream);

    let mut stdin_lines = FramedRead::new(
        stdin,
        TerminatedLines(LinesCodec::new_with_max_length(max_line_len)),
    );
    let mut pipe_writer = FramedWrite::new(pipe_tx, LinesCodec::new());
    let mut pipe_lines = FramedRead::new(
        pipe_rx,
        TerminatedLines(LinesCodec::new_with_max_length(max_line_len)),
    );
    let mut stdout_writer = FramedWrite::new(stdout, LinesCodec::new());

    let stdin_to_pipe = async move {
        while let Some(line) = stdin_lines.next().await {
            let line = line.map_err(RelayError::Stdin)?;
            if !line.trim().is_empty() {
                pipe_writer
                    .send(line)
                    .await
                    .map_err(RelayError::PipeWrite)?;
            }
        }
        SinkExt::<String>::close(&mut pipe_writer)
            .await
            .map_err(RelayError::PipeWrite)?;
        Ok::<(), RelayError>(())
    };

    let pipe_to_stdout = async move {
        while let Some(line) = pipe_lines.next().await {
            let line = line.map_err(RelayError::PipeRead)?;
            if !line.trim().is_empty() {
                stdout_writer.send(line).await.map_err(RelayError::Stdout)?;
            }
        }
        Ok::<(), RelayError>(())
    };

    tokio::pin!(stdin_to_pipe);
    tokio::pin!(pipe_to_stdout);

    tokio::select! {
        biased;
        res = &mut pipe_to_stdout => res,
        res = &mut stdin_to_pipe => {
            match res {
                Ok(()) => tokio::select! {
                    biased;
                    res = &mut pipe_to_stdout => res,
                    () = &mut gone => Err(RelayError::Disconnected),
                },
                Err(e) => Err(e),
            }
        }
        () = &mut gone => Err(RelayError::Disconnected),
    }
}
