use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bifrostlink::{
    Pipe, PipeStream, Rpc, Rtt,
    hello::{self, Methods},
};
use bifrostlink_noise::KeyPair;
use bifrostlink_noise::method::Responder;
use bifrostlink_ports::unix_socket::from_socket;
use sbx_acp_hook::cli::{RELAY_SECRET_FILE_ENV, RELAY_SOCKET_ENV, SECRET_FILE_ENV, SOCKET_ENV};
use sbx_acp_hook::protocol::{self, Address, Failed, Link, hook, relay};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::task::JoinHandle;

const BIN: &str = env!("CARGO_BIN_EXE_sbx-acp-hook");

type HookHandler = Arc<
    dyn Fn(
            Vec<u8>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, protocol::Error>> + Send>,
        > + Send
        + Sync,
>;
type RelayHandler = Arc<
    dyn Fn(PipeStream) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct HostService {
    rpc: bifrostlink::WeakRpc<Link>,
    on_hook: HookHandler,
    on_relay: RelayHandler,
}

impl hook::Server<Link> for HostService {
    async fn invoke(&self, _from: Address, payload: Vec<u8>) -> Result<Vec<u8>, protocol::Error> {
        (self.on_hook)(payload).await
    }
}

impl relay::Server<Link> for HostService {
    async fn open(&self, from: Address) -> Result<Pipe, protocol::Error> {
        let rpc = self.rpc.clone().upgrade().ok_or_else(|| Failed {
            message: "host rpc gone".to_owned(),
        })?;
        let (pipe, accept) = rpc
            .remote(from)
            .pipe("mcp-relay")
            .await
            .map_err(|e| Failed {
                message: e.to_string(),
            })?;
        let on_relay = self.on_relay.clone();
        tokio::spawn(async move {
            if let Ok(stream) = accept.accept().await {
                on_relay(stream).await;
            }
        });
        Ok(pipe)
    }
}

struct CliServer {
    dir: TempDir,
    socket: PathBuf,
    key_file: PathBuf,
    server_keys: KeyPair,
    task: JoinHandle<()>,
}

fn write_key_file(path: &Path, client: &KeyPair, server: &KeyPair, mode: u32) {
    let mut raw = Vec::with_capacity(64);
    raw.extend_from_slice(&client.secret());
    raw.extend_from_slice(&server.public());
    fs::write(path, &raw).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl CliServer {
    fn start(on_hook: HookHandler, on_relay: RelayHandler) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let socket = dir.path().join("hook.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();

        let server_keys = KeyPair::generate();
        let client_keys = KeyPair::generate();
        let key_file = dir.path().join("key");
        write_key_file(&key_file, &client_keys, &server_keys, 0o600);

        let expected_client = client_keys.public();
        let server_kp = server_keys.clone();

        let task = tokio::spawn(async move {
            let rpc = Rpc::<Link>::new(Address::Host);
            let svc = HostService {
                rpc: rpc.clone().downgrade(),
                on_hook,
                on_relay,
            };
            hook::Server::register_endpoints(svc.clone(), &rpc);
            relay::Server::register_endpoints(svc, &rpc);

            let next_id = AtomicU64::new(1);
            let methods =
                Methods::new().method(Responder::new(server_kp, move |k| *k == expected_client));

            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let rpc = rpc.clone();
                let methods = methods.clone();
                let id = next_id.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let Ok(link) =
                        hello::accept(from_socket(stream), &methods, &Address::Host, |_, _| {
                            Ok(Address::Client(id))
                        })
                        .await
                    else {
                        return;
                    };
                    let _ = rpc.add_link(link, Rtt(0));
                });
            }
        });

        Self {
            dir,
            socket,
            key_file,
            server_keys,
            task,
        }
    }

    fn shutdown(self) {
        self.task.abort();
    }
}

fn noop_hook() -> HookHandler {
    Arc::new(|_| Box::pin(async { Ok(Vec::new()) }))
}

fn noop_relay() -> RelayHandler {
    Arc::new(|_| Box::pin(async {}))
}

async fn run_bin(
    args: &[&str],
    envs: &[(&str, &Path)],
    cwd: Option<&Path>,
    stdin_data: &[u8],
) -> std::process::Output {
    let mut cmd = Command::new(BIN);
    cmd.args(args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().unwrap();
    {
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(stdin_data).await;
        let _ = stdin.shutdown().await;
    }
    child.wait_with_output().await.unwrap()
}

#[tokio::test]
async fn cli_hook_round_trip_via_flags_env_and_default_cwd_socket() {
    let server = CliServer::start(
        Arc::new(|payload| {
            Box::pin(async move {
                assert_eq!(payload, b"{\"hookEventName\":\"PreInvocation\"}");
                Ok(b"{\"ok\":true}".to_vec())
            })
        }),
        noop_relay(),
    );

    let out = run_bin(
        &[
            "hook",
            "--socket",
            server.socket.to_str().unwrap(),
            "--secret-file",
            server.key_file.to_str().unwrap(),
        ],
        &[],
        None,
        b"{\"hookEventName\":\"PreInvocation\"}",
    )
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"{\"ok\":true}");
    assert!(out.stderr.is_empty());

    let out = run_bin(
        &["hook"],
        &[
            (SOCKET_ENV, &server.socket),
            (SECRET_FILE_ENV, &server.key_file),
        ],
        None,
        b"{\"hookEventName\":\"PreInvocation\"}",
    )
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"{\"ok\":true}");

    let out = run_bin(
        &["hook", "--secret-file", server.key_file.to_str().unwrap()],
        &[],
        Some(server.dir.path()),
        b"{\"hookEventName\":\"PreInvocation\"}",
    )
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"{\"ok\":true}");

    server.shutdown();
}

#[tokio::test]
async fn cli_hook_rejects_bad_perms_argv_secret_wrong_key_and_rpc_error() {
    let server = CliServer::start(
        Arc::new(|_| {
            Box::pin(async {
                Err(Failed {
                    message: "denied by host".to_owned(),
                }
                .into())
            })
        }),
        noop_relay(),
    );

    let out = run_bin(&["hook", "--token", "nope"], &[], None, b"{}").await;
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("argv"));

    let bad_perm = server.dir.path().join("bad-perm");
    fs::copy(&server.key_file, &bad_perm).unwrap();
    fs::set_permissions(&bad_perm, fs::Permissions::from_mode(0o644)).unwrap();
    let out = run_bin(
        &[
            "hook",
            "--socket",
            server.socket.to_str().unwrap(),
            "--secret-file",
            bad_perm.to_str().unwrap(),
        ],
        &[],
        None,
        b"{}",
    )
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("insecure permissions"));

    let wrong_key = server.dir.path().join("wrong-key");
    write_key_file(&wrong_key, &KeyPair::generate(), &server.server_keys, 0o600);
    let out = run_bin(
        &[
            "hook",
            "--socket",
            server.socket.to_str().unwrap(),
            "--secret-file",
            wrong_key.to_str().unwrap(),
        ],
        &[],
        None,
        b"{}",
    )
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());

    let out = run_bin(
        &[
            "hook",
            "--socket",
            server.socket.to_str().unwrap(),
            "--secret-file",
            server.key_file.to_str().unwrap(),
        ],
        &[],
        None,
        b"{}",
    )
    .await;
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("denied by host"));

    server.shutdown();
}

#[tokio::test]
async fn cli_hook_large_body() {
    let big = vec![b'q'; 4 * 1024 * 1024];
    let expected = big.clone();
    let server = CliServer::start(
        Arc::new(move |payload| {
            let expected = expected.clone();
            Box::pin(async move {
                assert_eq!(payload, expected);
                Ok(vec![b'r'; 3 * 1024 * 1024])
            })
        }),
        noop_relay(),
    );

    let out = run_bin(
        &[
            "hook",
            "--socket",
            server.socket.to_str().unwrap(),
            "--secret-file",
            server.key_file.to_str().unwrap(),
        ],
        &[],
        None,
        &big,
    )
    .await;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout.len(), 3 * 1024 * 1024);
    assert!(out.stdout.iter().all(|&b| b == b'r'));

    server.shutdown();
}

#[tokio::test]
async fn cli_relay_bidirectional_and_clean_exit_on_stdin_eof() {
    let server = CliServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                let (r, mut w) = tokio::io::split(stream);
                w.write_all(b"{\"notify\":\"up\"}\n").await.unwrap();
                w.flush().await.unwrap();
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = format!("{{\"got\":{line}}}\n");
                    w.write_all(reply.as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                }
                w.shutdown().await.unwrap();
            })
        }),
    );

    let mut child = Command::new(BIN)
        .arg("relay")
        .env_clear()
        .env(RELAY_SOCKET_ENV, &server.socket)
        .env(RELAY_SECRET_FILE_ENV, &server.key_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();

    assert_eq!(
        stdout.next_line().await.unwrap().unwrap(),
        r#"{"notify":"up"}"#
    );

    stdin.write_all(b"\n   \n{\"id\":1}\n").await.unwrap();
    stdin.flush().await.unwrap();
    assert_eq!(
        stdout.next_line().await.unwrap().unwrap(),
        r#"{"got":{"id":1}}"#
    );

    drop(stdin);
    assert_eq!(stdout.next_line().await.unwrap(), None);
    let status = tokio::time::timeout(Duration::from_secs(5), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());

    server.shutdown();
}

#[tokio::test]
async fn cli_relay_exits_on_server_close_and_fails_on_abort() {
    let clean = CliServer::start(
        noop_hook(),
        Arc::new(|mut stream| {
            Box::pin(async move {
                stream.write_all(b"{\"done\":true}\n").await.unwrap();
                stream.shutdown().await.unwrap();
            })
        }),
    );
    let mut child = Command::new(BIN)
        .args([
            "relay",
            "--socket",
            clean.socket.to_str().unwrap(),
            "--secret-file",
            clean.key_file.to_str().unwrap(),
        ])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _keep_stdin = child.stdin.take().unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, b"{\"done\":true}\n");
    clean.shutdown();

    let aborted = CliServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                stream.abort("boom");
            })
        }),
    );
    let mut child = Command::new(BIN)
        .args([
            "relay",
            "--socket",
            aborted.socket.to_str().unwrap(),
            "--secret-file",
            aborted.key_file.to_str().unwrap(),
        ])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _keep_stdin = child.stdin.take().unwrap();
    let out = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    aborted.shutdown();
}

#[tokio::test]
async fn cli_hook_spawn_latency_measurement() {
    let server = CliServer::start(
        Arc::new(|_| Box::pin(async { Ok(b"{}".to_vec()) })),
        noop_relay(),
    );
    let args = [
        "hook",
        "--socket",
        server.socket.to_str().unwrap(),
        "--secret-file",
        server.key_file.to_str().unwrap(),
    ];
    let out = run_bin(&args, &[], None, b"{}").await;
    assert!(out.status.success());

    let iters = 20;
    let start = Instant::now();
    for _ in 0..iters {
        let out = run_bin(&args, &[], None, b"{}").await;
        assert!(out.status.success());
    }
    let avg = start.elapsed() / iters;
    eprintln!("avg spawned sbx-acp-hook hook latency: {avg:?}");
    server.shutdown();
}
