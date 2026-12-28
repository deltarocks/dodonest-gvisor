use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bifrostlink::{
    Pipe, PipeStream, Rpc, Rtt,
    hello::{self, HelloError, Methods},
};
use bifrostlink_noise::KeyPair;
use bifrostlink_noise::method::Responder;
use bifrostlink_ports::unix_socket::from_socket;
use sbx_acp_hook::auth::ClientAuth;
use sbx_acp_hook::hook::{HookError, run_hook};
use sbx_acp_hook::protocol::{self, Address, Failed, Link, hook, relay};
use sbx_acp_hook::relay::{RelayError, run_relay, run_relay_with_max_line_len};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;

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

struct TestServer {
    _dir: TempDir,
    socket: PathBuf,
    server_keys: KeyPair,
    client_keys: KeyPair,
    task: JoinHandle<()>,
}

impl TestServer {
    fn start(on_hook: HookHandler, on_relay: RelayHandler) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("bridge.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let server_keys = KeyPair::generate();
        let client_keys = KeyPair::generate();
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
            _dir: dir,
            socket,
            server_keys,
            client_keys,
            task,
        }
    }

    fn auth(&self) -> ClientAuth {
        ClientAuth::Noise {
            client: self.client_keys.clone(),
            server_public: self.server_keys.public(),
        }
    }

    fn shutdown(self) {
        self.task.abort();
    }
}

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

fn noop_relay() -> RelayHandler {
    Arc::new(|_| Box::pin(async {}))
}

fn noop_hook() -> HookHandler {
    Arc::new(|_| Box::pin(async { Ok(Vec::new()) }))
}

#[tokio::test]
async fn hook_round_trip_and_stdout_contains_only_response() {
    let server = TestServer::start(
        Arc::new(|payload| {
            Box::pin(async move {
                assert_eq!(
                    payload,
                    br#"{"hook":"PreInvocation","conversationId":"s1"}"#
                );
                Ok(br#"{"injectSteps":[{"userMessage":"hi"}]}"#.to_vec())
            })
        }),
        noop_relay(),
    );

    let mut stdout = Vec::new();
    run_hook(
        &server.socket,
        &server.auth(),
        &br#"{"hook":"PreInvocation","conversationId":"s1"}"#[..],
        &mut stdout,
    )
    .await
    .unwrap();

    assert_eq!(stdout, br#"{"injectSteps":[{"userMessage":"hi"}]}"#);
    server.shutdown();
}

#[tokio::test]
async fn hook_rejects_wrong_client_and_server_keys_with_empty_stdout() {
    let server = TestServer::start(
        Arc::new(|_| Box::pin(async { Ok(b"secret".to_vec()) })),
        noop_relay(),
    );

    let wrong_client = ClientAuth::Noise {
        client: KeyPair::generate(),
        server_public: server.server_keys.public(),
    };
    let mut stdout = Vec::new();
    let err = run_hook(&server.socket, &wrong_client, &b"{}"[..], &mut stdout)
        .await
        .unwrap_err();
    assert!(
        matches!(err, HookError::Hello(HelloError::Refused(_))),
        "unexpected: {err}"
    );
    assert!(stdout.is_empty());

    let wrong_server = ClientAuth::Noise {
        client: server.client_keys.clone(),
        server_public: KeyPair::generate().public(),
    };
    let mut stdout = Vec::new();
    let err = run_hook(&server.socket, &wrong_server, &b"{}"[..], &mut stdout)
        .await
        .unwrap_err();
    assert!(matches!(err, HookError::Hello(_)), "unexpected: {err}");
    assert!(stdout.is_empty());

    server.shutdown();
}

#[tokio::test]
async fn hook_server_error_returns_err_and_writes_nothing_to_stdout() {
    let server = TestServer::start(
        Arc::new(|_| {
            Box::pin(async {
                Err(Failed {
                    message: "bad hook payload".to_owned(),
                }
                .into())
            })
        }),
        noop_relay(),
    );

    let mut stdout = Vec::new();
    let err = run_hook(&server.socket, &server.auth(), &b"{}"[..], &mut stdout)
        .await
        .unwrap_err();
    assert!(matches!(err, HookError::Call(_)), "unexpected: {err}");
    assert!(err.to_string().contains("bad hook payload"));
    assert!(stdout.is_empty());

    server.shutdown();
}

#[tokio::test]
async fn hook_large_body_round_trip() {
    let big = vec![b'a'; 4 * 1024 * 1024];
    let expected = big.clone();
    let server = TestServer::start(
        Arc::new(move |payload| {
            let expected = expected.clone();
            Box::pin(async move {
                assert_eq!(payload.len(), expected.len());
                assert_eq!(payload, expected);
                Ok(vec![b'z'; 3 * 1024 * 1024])
            })
        }),
        noop_relay(),
    );

    let mut stdout = Vec::new();
    run_hook(&server.socket, &server.auth(), &big[..], &mut stdout)
        .await
        .unwrap();
    assert_eq!(stdout.len(), 3 * 1024 * 1024);
    assert!(stdout.iter().all(|&b| b == b'z'));

    server.shutdown();
}

#[tokio::test]
async fn hook_host_disconnect_mid_call_fails_cleanly() {
    let arrived = Arc::new(Notify::new());
    let arrived_srv = arrived.clone();
    let (drop_tx, drop_rx) = oneshot::channel::<()>();

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bridge.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_keys = KeyPair::generate();
    let client_keys = KeyPair::generate();
    let expected_client = client_keys.public();
    let server_kp = server_keys.clone();

    let server_task = tokio::spawn(async move {
        let rpc = Rpc::<Link>::new(Address::Host);
        let svc = HostService {
            rpc: rpc.clone().downgrade(),
            on_hook: Arc::new(move |_| {
                let arrived = arrived_srv.clone();
                Box::pin(async move {
                    arrived.notify_one();
                    std::future::pending::<Result<Vec<u8>, protocol::Error>>().await
                })
            }),
            on_relay: noop_relay(),
        };
        hook::Server::register_endpoints(svc, &rpc);

        let (stream, _) = listener.accept().await.unwrap();
        let methods =
            Methods::new().method(Responder::new(server_kp, move |k| *k == expected_client));
        let link = hello::accept(from_socket(stream), &methods, &Address::Host, |_, _| {
            Ok(Address::Client(1))
        })
        .await
        .unwrap();
        rpc.add_link(link, Rtt(0)).unwrap();
        let _ = drop_rx.await;
        rpc.remove_direct(Address::Client(1));
        drop(rpc);
    });

    let auth = ClientAuth::Noise {
        client: client_keys,
        server_public: server_keys.public(),
    };
    let hook_task = tokio::spawn(async move {
        let mut stdout = Vec::new();
        let res = run_hook(&socket, &auth, &b"{}"[..], &mut stdout).await;
        (res, stdout)
    });

    arrived.notified().await;
    let _ = drop_tx.send(());
    server_task.await.unwrap();

    let (res, stdout) = tokio::time::timeout(Duration::from_secs(5), hook_task)
        .await
        .expect("hook did not hang on host disconnect")
        .unwrap();
    assert!(res.is_err());
    assert!(stdout.is_empty());
}

#[tokio::test]
async fn hook_missing_socket_fails() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope.sock");
    let auth = ClientAuth::Noise {
        client: KeyPair::generate(),
        server_public: KeyPair::generate().public(),
    };
    let mut stdout = Vec::new();
    let err = run_hook(&missing, &auth, &b"{}"[..], &mut stdout)
        .await
        .unwrap_err();
    assert!(matches!(err, HookError::Connect { .. }));
    assert!(stdout.is_empty());
}

#[tokio::test]
async fn relay_bidirectional_framing_and_client_eof_close() {
    let server = TestServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                let (r, mut w) = tokio::io::split(stream);
                w.write_all(b"{\"method\":\"notifications/ready\"}\n")
                    .await
                    .unwrap();
                w.flush().await.unwrap();

                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let reply = format!("{{\"echo\":{line}}}\n");
                    w.write_all(reply.as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                }
                w.shutdown().await.unwrap();
            })
        }),
    );

    let (mut stdin_tx, stdin_rx) = tokio::io::duplex(64 * 1024);
    let (stdout_tx, stdout_rx) = tokio::io::duplex(64 * 1024);

    let socket = server.socket.clone();
    let auth = server.auth();
    let relay_task =
        tokio::spawn(async move { run_relay(&socket, &auth, stdin_rx, stdout_tx).await });

    let mut out_lines = BufReader::new(stdout_rx).lines();
    assert_eq!(
        out_lines.next_line().await.unwrap().unwrap(),
        r#"{"method":"notifications/ready"}"#
    );

    stdin_tx
        .write_all(b"\n   \n{\"id\":1}\n{\"id\":2}\n")
        .await
        .unwrap();
    stdin_tx.flush().await.unwrap();

    assert_eq!(
        out_lines.next_line().await.unwrap().unwrap(),
        r#"{"echo":{"id":1}}"#
    );
    assert_eq!(
        out_lines.next_line().await.unwrap().unwrap(),
        r#"{"echo":{"id":2}}"#
    );

    drop(stdin_tx);
    assert_eq!(out_lines.next_line().await.unwrap(), None);
    relay_task.await.unwrap().unwrap();
    server.shutdown();
}

#[tokio::test]
async fn relay_large_lines_both_directions() {
    let big_val = "x".repeat(2 * 1024 * 1024);
    let expected = format!("{{\"big\":\"{big_val}\"}}");
    let expected_srv = expected.clone();

    let server = TestServer::start(
        noop_hook(),
        Arc::new(move |stream| {
            let expected_srv = expected_srv.clone();
            Box::pin(async move {
                let (r, mut w) = tokio::io::split(stream);
                let mut lines = BufReader::new(r).lines();
                let line = lines.next_line().await.unwrap().unwrap();
                assert_eq!(line, expected_srv);
                w.write_all(line.as_bytes()).await.unwrap();
                w.write_all(b"\n").await.unwrap();
                w.shutdown().await.unwrap();
            })
        }),
    );

    let (mut stdin_tx, stdin_rx) = tokio::io::duplex(256 * 1024);
    let (stdout_tx, stdout_rx) = tokio::io::duplex(256 * 1024);

    let socket = server.socket.clone();
    let auth = server.auth();
    let relay_task =
        tokio::spawn(async move { run_relay(&socket, &auth, stdin_rx, stdout_tx).await });

    let payload = format!("{expected}\n");
    let writer = tokio::spawn(async move {
        stdin_tx.write_all(payload.as_bytes()).await.unwrap();
        stdin_tx.shutdown().await.unwrap();
    });

    let mut out_lines = BufReader::new(stdout_rx).lines();
    let got = out_lines.next_line().await.unwrap().unwrap();
    assert_eq!(got.len(), expected.len());
    assert_eq!(got, expected);
    assert_eq!(out_lines.next_line().await.unwrap(), None);

    writer.await.unwrap();
    relay_task.await.unwrap().unwrap();
    server.shutdown();
}

#[tokio::test]
async fn relay_server_clean_close_exits_ok_while_stdin_stays_open() {
    let server = TestServer::start(
        noop_hook(),
        Arc::new(|mut stream| {
            Box::pin(async move {
                stream.write_all(b"{\"bye\":true}\n").await.unwrap();
                stream.shutdown().await.unwrap();
            })
        }),
    );

    let (_stdin_tx, stdin_rx) = tokio::io::duplex(4096);
    let (stdout_tx, stdout_rx) = tokio::io::duplex(4096);

    let socket = server.socket.clone();
    let auth = server.auth();
    let relay_task =
        tokio::spawn(async move { run_relay(&socket, &auth, stdin_rx, stdout_tx).await });

    let mut out_lines = BufReader::new(stdout_rx).lines();
    assert_eq!(
        out_lines.next_line().await.unwrap().unwrap(),
        r#"{"bye":true}"#
    );
    assert_eq!(out_lines.next_line().await.unwrap(), None);

    tokio::time::timeout(Duration::from_secs(5), relay_task)
        .await
        .expect("relay exited on server close without waiting for stdin")
        .unwrap()
        .unwrap();
    server.shutdown();
}

#[tokio::test]
async fn relay_server_pipe_abort_returns_error() {
    let server = TestServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                stream.abort("session terminated");
            })
        }),
    );

    let (_stdin_tx, stdin_rx) = tokio::io::duplex(4096);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(4096);

    let res = tokio::time::timeout(
        Duration::from_secs(5),
        run_relay(&server.socket, &server.auth(), stdin_rx, stdout_tx),
    )
    .await
    .expect("relay did not hang on abort");
    assert!(
        matches!(res, Err(RelayError::PipeRead(_))),
        "unexpected: {res:?}"
    );
    server.shutdown();
}

#[tokio::test]
async fn relay_rejects_wrong_key() {
    let server = TestServer::start(noop_hook(), noop_relay());
    let wrong = ClientAuth::Noise {
        client: KeyPair::generate(),
        server_public: server.server_keys.public(),
    };
    let (_stdin_tx, stdin_rx) = tokio::io::duplex(1024);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(1024);

    let err = run_relay(&server.socket, &wrong, stdin_rx, stdout_tx)
        .await
        .unwrap_err();
    assert!(
        matches!(err, RelayError::Hello(HelloError::Refused(_))),
        "unexpected: {err}"
    );
    server.shutdown();
}

#[tokio::test]
async fn hook_parallel_calls_get_unique_addresses() {
    let server = TestServer::start(
        Arc::new(|payload| {
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                Ok(payload)
            })
        }),
        noop_relay(),
    );

    let mut tasks = Vec::new();
    for i in 0..10 {
        let socket = server.socket.clone();
        let auth = server.auth();
        tasks.push(tokio::spawn(async move {
            let msg = format!("{{\"n\":{i}}}");
            let mut out = Vec::new();
            run_hook(&socket, &auth, msg.as_bytes(), &mut out)
                .await
                .unwrap();
            assert_eq!(out, msg.as_bytes());
        }));
    }
    for t in tasks {
        t.await.unwrap();
    }
    server.shutdown();
}

#[tokio::test]
async fn relay_host_disconnect_mid_session_fails_cleanly() {
    let opened = Arc::new(Notify::new());
    let opened_srv = opened.clone();
    let (drop_tx, drop_rx) = oneshot::channel::<()>();

    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("bridge.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let server_keys = KeyPair::generate();
    let client_keys = KeyPair::generate();
    let expected_client = client_keys.public();
    let server_kp = server_keys.clone();

    let server_task = tokio::spawn(async move {
        let rpc = Rpc::<Link>::new(Address::Host);
        let svc = HostService {
            rpc: rpc.clone().downgrade(),
            on_hook: noop_hook(),
            on_relay: Arc::new(move |stream| {
                let opened = opened_srv.clone();
                Box::pin(async move {
                    let _keep = stream;
                    opened.notify_one();
                    std::future::pending::<()>().await;
                })
            }),
        };
        relay::Server::register_endpoints(svc, &rpc);

        let (stream, _) = listener.accept().await.unwrap();
        let methods =
            Methods::new().method(Responder::new(server_kp, move |k| *k == expected_client));
        let link = hello::accept(from_socket(stream), &methods, &Address::Host, |_, _| {
            Ok(Address::Client(1))
        })
        .await
        .unwrap();
        rpc.add_link(link, Rtt(0)).unwrap();
        let _ = drop_rx.await;
        rpc.remove_direct(Address::Client(1));
        drop(rpc);
    });

    let auth = ClientAuth::Noise {
        client: client_keys,
        server_public: server_keys.public(),
    };
    let (_stdin_tx, stdin_rx) = tokio::io::duplex(1024);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(1024);

    let relay_task =
        tokio::spawn(async move { run_relay(&socket, &auth, stdin_rx, stdout_tx).await });

    opened.notified().await;
    let _ = drop_tx.send(());
    server_task.await.unwrap();

    let res = tokio::time::timeout(Duration::from_secs(5), relay_task)
        .await
        .expect("relay did not hang on host disconnect")
        .unwrap();
    assert!(res.is_err(), "expected error on host disconnect, got Ok");
}

#[tokio::test]
async fn relay_drops_unterminated_trailing_line_at_eof() {
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let seen_srv = seen.clone();
    let server = TestServer::start(
        noop_hook(),
        Arc::new(move |stream| {
            let seen_srv = seen_srv.clone();
            Box::pin(async move {
                let (r, mut w) = tokio::io::split(stream);
                let mut lines = BufReader::new(r).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    seen_srv.lock().await.push(line);
                }
                w.write_all(b"{\"ok\":true}\ntrailing-no-newline")
                    .await
                    .unwrap();
                w.shutdown().await.unwrap();
            })
        }),
    );

    let (mut stdin_tx, stdin_rx) = tokio::io::duplex(4096);
    let (stdout_tx, stdout_rx) = tokio::io::duplex(4096);
    let socket = server.socket.clone();
    let auth = server.auth();
    let relay_task =
        tokio::spawn(async move { run_relay(&socket, &auth, stdin_rx, stdout_tx).await });

    stdin_tx
        .write_all(b"{\"id\":1}\npartial-without-newline")
        .await
        .unwrap();
    stdin_tx.shutdown().await.unwrap();

    let mut out_lines = BufReader::new(stdout_rx).lines();
    assert_eq!(
        out_lines.next_line().await.unwrap().unwrap(),
        r#"{"ok":true}"#
    );
    assert_eq!(out_lines.next_line().await.unwrap(), None);
    relay_task.await.unwrap().unwrap();

    assert_eq!(*seen.lock().await, vec![r#"{"id":1}"#]);
    server.shutdown();
}

#[tokio::test]
async fn relay_rejects_invalid_utf8_in_both_directions() {
    let server = TestServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                let (_r, mut w) = tokio::io::split(stream);
                w.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
                w.shutdown().await.unwrap();
            })
        }),
    );

    let (_stdin_tx, stdin_rx) = tokio::io::duplex(1024);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(1024);
    let err = run_relay(&server.socket, &server.auth(), stdin_rx, stdout_tx)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayError::PipeRead(_)), "unexpected: {err}");
    server.shutdown();

    let server2 = TestServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                let _keep = stream;
                std::future::pending::<()>().await;
            })
        }),
    );
    let (mut stdin_tx, stdin_rx) = tokio::io::duplex(1024);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(1024);
    stdin_tx.write_all(&[0xff, 0xfe, b'\n']).await.unwrap();
    stdin_tx.shutdown().await.unwrap();
    let err = run_relay(&server2.socket, &server2.auth(), stdin_rx, stdout_tx)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayError::Stdin(_)), "unexpected: {err}");
    server2.shutdown();
}

#[tokio::test]
async fn relay_rejects_line_exceeding_max_length() {
    let server = TestServer::start(
        noop_hook(),
        Arc::new(|stream| {
            Box::pin(async move {
                let _keep = stream;
                std::future::pending::<()>().await;
            })
        }),
    );
    let (mut stdin_tx, stdin_rx) = tokio::io::duplex(1024);
    let (stdout_tx, _stdout_rx) = tokio::io::duplex(1024);
    stdin_tx.write_all(b"0123456789abcdef\n").await.unwrap();
    stdin_tx.shutdown().await.unwrap();
    let err = run_relay_with_max_line_len(&server.socket, &server.auth(), stdin_rx, stdout_tx, 8)
        .await
        .unwrap_err();
    assert!(matches!(err, RelayError::Stdin(_)), "unexpected: {err}");
    assert!(err.to_string().contains("max line length"));
    server.shutdown();
}

#[tokio::test]
async fn hook_latency_measure() {
    let server = TestServer::start(
        Arc::new(|_| Box::pin(async { Ok(b"{}".to_vec()) })),
        noop_relay(),
    );
    let auth = server.auth();

    let mut out = Vec::new();
    run_hook(&server.socket, &auth, &b"{}"[..], &mut out)
        .await
        .unwrap();

    let iters = 20;
    let start = Instant::now();
    for _ in 0..iters {
        out.clear();
        run_hook(&server.socket, &auth, &b"{}"[..], &mut out)
            .await
            .unwrap();
    }
    let avg = start.elapsed() / iters;
    eprintln!("avg Noise IK UDS hook RPC latency: {avg:?}");
    assert!(avg < Duration::from_millis(50), "hook too slow: {avg:?}");
    server.shutdown();
}
