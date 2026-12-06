//! Native host against loopback servers on ephemeral ports and temp directories.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used)]

use futures::{FutureExt, SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{collections::BTreeMap, rc::Rc, sync::Arc, time::Duration};
use t3_client::platform::*;
use t3_platform::{EphemeralSecretStore, HostExtension, NativeConfig, NativePlatform, Timeouts};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request as Upgrade, Response as UpgradeResponse},
    http::HeaderValue,
    protocol::{
        CloseFrame,
        frame::{
            Frame as WireFrame,
            coding::{CloseCode, Data, OpCode},
        },
    },
};

const SOCKET_DEADLINE: Duration = Duration::from_secs(30);

struct SharedSecrets(Arc<EphemeralSecretStore>);
impl t3_platform::SecretKeyStore for SharedSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        self.0.load(id)
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.0.store(id, secret)
    }
    fn delete(&self, id: &str) -> Result<(), t3_platform::SecretStoreError> {
        self.0.delete(id)
    }
}

fn config(dir: &std::path::Path, secrets: &Arc<EphemeralSecretStore>) -> NativeConfig {
    let mut config = NativeConfig::new(dir, Box::new(SharedSecrets(secrets.clone())));
    config.timeouts = Timeouts {
        connect: Duration::from_secs(5),
        http: Duration::from_millis(400),
        close: Duration::from_millis(200),
    };
    config
}

async fn platform() -> (NativePlatform, tempfile::TempDir, Arc<EphemeralSecretStore>) {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    (platform, dir, secrets)
}

fn key(namespace: &str, record: &str) -> StorageKey {
    StorageKey::new(
        namespace,
        Some(serde_json::from_value(json!("env-1")).unwrap()),
        record,
    )
}
fn put(key: &StorageKey, value: &[u8]) -> StorageWrite {
    StorageWrite {
        key: key.clone(),
        value: Some(value.to_vec()),
    }
}

#[tokio::test]
async fn storage_round_trips_both_areas_and_survives_reopen() {
    let (platform, dir, secrets) = platform().await;
    let token = key("connection-credential", "route");
    let cache = key("cache.shell", "current");
    platform
        .write(StorageArea::Secure, vec![put(&token, b"secret-bearer")])
        .await
        .unwrap();
    platform
        .write(StorageArea::Ordinary, vec![put(&cache, b"{}")])
        .await
        .unwrap();
    assert_eq!(
        platform
            .get(StorageArea::Ordinary, token.clone())
            .await
            .unwrap(),
        None,
        "areas are separate"
    );
    drop(platform);
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(reopened.open_report().discarded_secure_records, 0);
    assert_eq!(
        reopened
            .get(StorageArea::Secure, token.clone())
            .await
            .unwrap(),
        Some(b"secret-bearer".to_vec())
    );
    assert_eq!(
        reopened
            .list(StorageArea::Ordinary, "cache.shell".into())
            .await
            .unwrap(),
        vec![cache]
    );
    assert!(!format!("{reopened:?}").contains("secret-bearer"));
}

#[tokio::test]
async fn committed_writes_announce_their_keys_and_failed_transactions_announce_nothing() {
    let (platform, _dir, _) = platform().await;
    let mut events = platform.events();
    let guard = key("routing-grant", "current");
    let other = key("query", "a");
    let stale = StorageTransaction {
        conditions: vec![StorageCondition {
            area: StorageArea::Ordinary,
            key: guard.clone(),
            expected: Some(b"never".to_vec()),
        }],
        ordinary: vec![put(&other, b"1")],
        secure: vec![put(&guard, b"2")],
    };
    assert!(!platform.transaction(stale).await.unwrap());
    assert_eq!(
        platform
            .get(StorageArea::Ordinary, other.clone())
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        platform
            .get(StorageArea::Secure, guard.clone())
            .await
            .unwrap(),
        None
    );
    let fresh = StorageTransaction {
        conditions: vec![StorageCondition {
            area: StorageArea::Ordinary,
            key: guard.clone(),
            expected: None,
        }],
        ordinary: vec![put(&guard, b"g")],
        secure: vec![put(&other, b"s")],
    };
    assert!(platform.transaction(fresh).await.unwrap());
    platform.event_sender().emit(PlatformEvent::Foreground);
    let mut seen = Vec::new();
    while let Some(event) = events.next().await {
        if event == PlatformEvent::Foreground {
            break;
        }
        seen.push(event);
    }
    assert_eq!(
        seen,
        vec![
            PlatformEvent::StorageChanged(guard),
            PlatformEvent::StorageChanged(other)
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn sleep_and_monotonic_time_follow_the_runtime_clock() {
    let (platform, _dir, _) = platform().await;
    let before = platform.monotonic_ms();
    platform.sleep(60_000).await;
    assert!(platform.monotonic_ms() - before >= 60_000);
    assert!(platform.now_epoch_ms() > 1_600_000_000_000);
    let a = platform.random_bytes(32).unwrap();
    let b = platform.random_bytes(32).unwrap();
    assert_eq!(a.len(), 32);
    assert_ne!(a, b);
}

/// Reads one HTTP/1.1 request head and its fixed-length body.
async fn read_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head_end = loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "client closed before sending a request");
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let head = String::from_utf8(buffer[..head_end].to_vec()).unwrap();
    let length = head
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|v| v.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = buffer[head_end..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.unwrap();
        body.extend_from_slice(&chunk[..read]);
    }
    (head, body)
}

async fn bind() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, format!("127.0.0.1:{port}"))
}

fn request(url: String, max: usize) -> HttpRequest {
    HttpRequest {
        method: "POST".into(),
        url,
        headers: BTreeMap::from([("x-probe".into(), "1".into())]),
        body: b"payload".to_vec(),
        credentials: Credentials::Omit,
        max_response_bytes: max,
    }
}

#[tokio::test]
async fn http_sends_method_headers_and_body_and_returns_status_headers_and_body() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (head, body) = read_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 5\r\nX-Reply: a\r\nX-Reply: b\r\n\r\nhello")
            .await
            .unwrap();
        (head, body)
    };
    let (response, (head, body)) = tokio::join!(
        platform.http(request(format!("http://{address}/api/x?y=1"), 1024)),
        server
    );
    let response = response.unwrap();
    assert!(head.starts_with("POST /api/x?y=1 HTTP/1.1\r\n"));
    assert!(head.to_ascii_lowercase().contains("x-probe: 1\r\n"));
    assert_eq!(body, b"payload");
    assert_eq!(response.status, 201);
    assert_eq!(response.body, b"hello");
    assert_eq!(
        response.headers.get("x-reply").map(String::as_str),
        Some("a, b")
    );
}

#[tokio::test]
async fn http_does_not_follow_redirects() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        stream
            .write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{address}/elsewhere\r\nContent-Length: 5\r\n\r\nmoved").as_bytes())
            .await
            .unwrap();
        // A followed redirect would arrive as a second request on this listener.
        tokio::time::timeout(Duration::from_millis(300), listener.accept())
            .await
            .is_err()
    };
    let (response, no_second_request) = tokio::join!(
        platform.http(request(format!("http://{address}/"), 1024)),
        server
    );
    let response = response.unwrap();
    assert_eq!(response.status, 302);
    assert_eq!(response.body, b"moved");
    assert!(no_second_request);
}

#[tokio::test]
async fn manual_redirects_skip_the_intermediate_body_and_cap_the_final_checksum() {
    let (platform, _dir, _) = platform().await;
    let location = "https://openvsx.eclipsecontent.org/demo/theme/1/checksum";
    let get = |address: &str| HttpRequest {
        method: "GET".into(),
        body: Vec::new(),
        ..request(format!("http://{address}/"), 256)
    };
    for declared in [300, 12] {
        let (listener, address) = bind().await;
        let (release, held) = oneshot::channel::<()>();
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            stream
            .write_all(
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: {declared}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
            // The server withholds the advertised HTML until the client has accepted the headers.
            let _ = held.await;
        };
        let client = async {
            let response = platform.http_without_redirect_body(get(&address)).await;
            drop(release);
            response
        };
        let (response, ()) = tokio::join!(client, server);
        let redirect = response.expect("redirect headers before its body");
        assert_eq!(redirect.status, 302);
        assert_eq!(redirect.headers["location"], location);
        assert!(redirect.body.is_empty());
    }

    for size in [64, 300] {
        let (listener, address) = bind().await;
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            stream.write_all(&vec![b'a'; size]).await.unwrap();
        };
        let (reply, ()) = tokio::join!(platform.http_without_redirect_body(get(&address)), server);
        if size == 64 {
            assert_eq!(reply.unwrap().body, vec![b'a'; 64]);
        } else {
            assert_eq!(reply, Err(PlatformError::TooLarge));
        }
    }
}

#[tokio::test]
async fn http_bodies_over_the_cap_fail_with_and_without_a_length() {
    let (platform, _dir, _) = platform().await;
    for declared in [true, false] {
        let (listener, address) = bind().await;
        let server = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            read_request(&mut stream).await;
            let head = if declared {
                "HTTP/1.1 200 OK\r\nContent-Length: 4096\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n"
            };
            stream.write_all(head.as_bytes()).await.unwrap();
            // The client may hang up mid-body; that is the point.
            let _ = stream.write_all(&[b'x'; 4096]).await;
        };
        let (response, ()) = tokio::join!(
            platform.http(request(format!("http://{address}/"), 1000)),
            server
        );
        assert_eq!(
            response,
            Err(PlatformError::TooLarge),
            "declared={declared}"
        );
    }
    // The cap is inclusive.
    let (listener, address) = bind().await;
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n0123456789")
            .await
            .unwrap();
    };
    let (response, ()) = tokio::join!(
        platform.http(request(format!("http://{address}/"), 10)),
        server
    );
    assert_eq!(response.unwrap().body, b"0123456789");
}

#[tokio::test]
async fn http_to_a_silent_server_times_out_instead_of_hanging() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let (hold, held) = oneshot::channel::<()>();
    let server = async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        let _ = held.await;
        drop(stream);
    };
    let client = async move {
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            platform.http(request(format!("http://{address}/"), 10)),
        )
        .await
        .expect("the HTTP timeout did not fire");
        drop(hold);
        result
    };
    let (result, ()) = tokio::join!(client, server);
    assert!(
        matches!(result, Err(PlatformError::Network(_))),
        "{result:?}"
    );
}

#[tokio::test]
async fn dropping_an_http_request_closes_its_connection() {
    // A long HTTP timeout, so only cancellation can close the connection within the bound.
    let dir = tempfile::tempdir().unwrap();
    let mut patient = config(dir.path(), &Arc::new(EphemeralSecretStore::default()));
    patient.timeouts.http = Duration::from_secs(600);
    let platform = NativePlatform::open(patient).await.unwrap();
    let (listener, address) = bind().await;
    let (received, request_seen) = oneshot::channel();
    let server = async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        received.send(()).unwrap();
        let mut rest = [0_u8; 16];
        // Bounded so a request that keeps running fails the test instead of hanging it.
        tokio::time::timeout(SOCKET_DEADLINE, stream.read(&mut rest))
            .await
            .expect("the dropped request kept its connection open for 30 s")
            .unwrap_or(0)
    };
    let client = async move {
        let mut pending = platform.http(request(format!("http://{address}/"), 10));
        tokio::select! {
            _ = &mut pending => panic!("server never answers"),
            _ = request_seen => {}
        }
        drop(pending);
    };
    let ((), eof) = tokio::join!(client, server);
    assert_eq!(eof, 0, "the aborted request's socket reaches EOF");
}

#[tokio::test]
async fn http_rejects_non_http_urls_and_invalid_headers_before_sending() {
    let (platform, _dir, _) = platform().await;
    for url in ["file:///etc/hosts", "ws://127.0.0.1:1/"] {
        assert!(matches!(
            platform.http(request(url.into(), 10)).await,
            Err(PlatformError::InvalidData(_))
        ));
    }
    let mut bad = request("http://127.0.0.1:1/".into(), 10);
    bad.headers.insert("x-bad".into(), "line\nbreak".into());
    assert!(matches!(
        platform.http(bad).await,
        Err(PlatformError::InvalidData(_))
    ));
}

type ServerSocket = tokio_tungstenite::WebSocketStream<TcpStream>;

#[allow(
    clippy::result_large_err,
    reason = "the handshake callback's error type is tungstenite's"
)]
async fn accept(listener: &TcpListener, protocol: Option<&'static str>) -> ServerSocket {
    let (stream, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_hdr_async(
        stream,
        move |_: &Upgrade, mut response: UpgradeResponse| {
            if let Some(protocol) = protocol {
                response
                    .headers_mut()
                    .insert("sec-websocket-protocol", HeaderValue::from_static(protocol));
            }
            Ok(response)
        },
    )
    .await
    .unwrap()
}

fn socket_request(address: &str, protocols: &[&str]) -> SocketRequest {
    SocketRequest {
        url: format!("ws://{address}/ws?wsTicket=secret"),
        protocols: protocols.iter().map(|p| (*p).to_owned()).collect(),
    }
}

struct Echo;
impl t3_rpc::Handler for Echo {
    fn handle(&mut self, request: t3_rpc::Request) -> t3_rpc::HandlerOutput {
        let payload = request.payload;
        t3_rpc::HandlerOutput::Unary(
            async move { t3_rpc::Exit::success(json!({ "echo": payload })) }.boxed_local(),
        )
    }
}

#[tokio::test]
async fn websocket_carries_effect_rpc_to_a_real_t3_rpc_server() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let socket = accept(&listener, None).await;
        let (sink, stream) = socket.split();
        let sink = sink.with(|frame: t3_rpc::Frame| {
            futures::future::ready(Ok::<_, tokio_tungstenite::tungstenite::Error>(
                match frame {
                    t3_rpc::Frame::Text(text) => Message::text(text),
                    t3_rpc::Frame::Binary(bytes) => Message::binary(bytes),
                },
            ))
        });
        let stream = stream.filter_map(|message| {
            futures::future::ready(match message {
                Ok(Message::Text(text)) => Some(Ok(t3_rpc::Frame::Text(text.as_str().to_owned()))),
                Ok(Message::Binary(bytes)) => Some(Ok(t3_rpc::Frame::Binary(bytes.to_vec()))),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
        });
        let mut server = t3_rpc::AsyncServer::new(Box::pin(sink), Box::pin(stream), Echo);
        server.state.register("echo", t3_rpc::CallKind::Unary);
        let _ = server.run().await;
    };
    let client = async {
        let mut socket = platform
            .websocket(socket_request(&address, &[]))
            .await
            .unwrap();
        let request = t3_rpc::ClientMessage::Request(t3_rpc::Request::new(
            7_u64.into(),
            "echo",
            json!({"n": 1}),
        ));
        socket
            .send(t3_rpc::codec::encode(&request).unwrap())
            .await
            .unwrap();
        let reply = socket.receive().await.unwrap().unwrap();
        let messages: Vec<t3_rpc::ServerMessage> = t3_rpc::codec::decode(&reply).unwrap();
        socket.close().await.unwrap();
        assert_eq!(socket.receive().await.unwrap(), None);
        assert_eq!(
            socket.send(t3_rpc::Frame::Text("late".into())).await,
            Err(PlatformError::Closed)
        );
        messages
    };
    let (messages, ()) = tokio::join!(client, server);
    let encoded = serde_json::to_value(&messages[0]).unwrap();
    assert_eq!(encoded["_tag"], "Exit");
    assert_eq!(
        encoded["requestId"],
        serde_json::to_value(t3_rpc::RequestId::from(7_u64)).unwrap()
    );
    assert_eq!(encoded["exit"]["value"], json!({"echo": {"n": 1}}));
}

#[tokio::test]
async fn a_native_rpc_write_without_a_reply_is_unknown_even_if_flush_is_cancelled() {
    use t3_client::{
        authorization::{AuthorizedEnvironment, HttpAuthorization, RemoteAuthorization, Sensitive},
        connection::{SessionFactory, socket::PlatformSessionFactory},
        environment::SessionIdentity,
        rpc::{RpcCallError, RpcEndpoint},
        types::{EnvironmentId, Generation},
    };
    use t3_contracts::rpc::WsOrchestrationV2DispatchCommandRpc;

    let (platform, _dir, _) = platform().await;
    let platform = Rc::new(platform);
    let authorization = RemoteAuthorization::direct(platform.clone());
    let identity = SessionIdentity {
        environment: EnvironmentId("native-test".into()),
        generation: Generation(1),
        account: None,
        dpop_thumbprint: None,
    };
    authorization.begin_session(&identity).await.unwrap();
    let factory = PlatformSessionFactory::new(platform, authorization);
    // The small request reaches the peer in full. The large one must still be flushing
    // when the client invalidates the session: the peer's window is small and it reads only the header.
    const LARGE: usize = 8 * 1024 * 1024;
    for title_size in [1, LARGE] {
        let listener = tokio::net::TcpSocket::new_v4().unwrap();
        listener.set_recv_buffer_size(4096).unwrap();
        listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = listener.listen(2).unwrap();
        let address = listener.local_addr().unwrap();
        let prepared = AuthorizedEnvironment {
            session: identity.clone(),
            http_base_url: format!("http://{address}"),
            socket_url: Sensitive(format!("ws://{address}/ws")),
            authorization: HttpAuthorization::Bearer(Sensitive("fixture".into())),
            descriptor: None,
        };
        let (header_read, reading) = oneshot::channel();
        let (client_finished, finished) = oneshot::channel();
        let server = async {
            let (mut http, _) = listener.accept().await.unwrap();
            let (head, _) = read_request(&mut http).await;
            assert!(head.starts_with("GET /api/auth/session "));
            let body = json!({
                "authenticated": true,
                "auth": {"policy":"remote-reachable","bootstrapMethods":[],"sessionMethods":[],"sessionCookieName":"session"},
                "permissions": ["orchestration:operate"]
            });
            let body = body.to_string();
            http.write_all(format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            ).as_bytes()).await.unwrap();
            drop(http);

            let mut socket = accept(&listener, None).await;
            if title_size == LARGE {
                let mut stream = socket.into_inner();
                let mut header = [0; 14];
                stream.read_exact(&mut header).await.unwrap();
                assert_eq!(header[0], 0x81, "final WebSocket text frame");
                assert_eq!(header[1], 0xff, "masked frame with 64-bit length");
                let len = u64::from_be_bytes(header[2..10].try_into().unwrap());
                assert!(len > LARGE as u64, "large RPC frame");
                header_read.send(()).unwrap();
                finished.await.unwrap();
            } else {
                let message = socket.next().await.unwrap().unwrap().into_text().unwrap();
                let requests: Vec<t3_rpc::ClientMessage> =
                    t3_rpc::codec::decode(&t3_rpc::Frame::Text(message.to_string())).unwrap();
                assert!(matches!(
                    requests.as_slice(),
                    [t3_rpc::ClientMessage::Request(request)]
                        if request.tag == "orchestration.dispatchCommand"
                ));
            }
        };
        let client = async {
            let session = factory.open(&prepared).await.unwrap();
            let input = serde_json::from_value(json!({
                "type": "thread.metadata.update",
                "commandId": "command",
                "threadId": "thread",
                "title": "a".repeat(title_size),
            }))
            .unwrap();
            let invalidate_after_header = async {
                if title_size == LARGE {
                    reading.await.unwrap();
                    session.invalidate();
                }
            };
            let (outcome, (), ()) = futures::join!(
                session.command::<WsOrchestrationV2DispatchCommandRpc>(input),
                session.run(),
                invalidate_after_header,
            );
            assert!(
                matches!(outcome, Err(RpcCallError::Unknown)),
                "title size {title_size}: {outcome:?}"
            );
            if title_size == LARGE {
                client_finished.send(()).unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(15), async {
            tokio::join!(client, server);
        })
        .await
        .expect("loopback RPC and peer shutdown");
    }
}

#[tokio::test]
async fn a_dropped_receive_loses_no_frame_and_peer_close_ends_the_stream() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let (go, start) = oneshot::channel::<()>();
    let server = async {
        let mut socket = accept(&listener, None).await;
        start.await.unwrap();
        socket.send(Message::text("one")).await.unwrap();
        socket.send(Message::binary(vec![2_u8])).await.unwrap();
        socket
            .close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "viewer denied".into(),
            }))
            .await
            .unwrap();
    };
    let client = async {
        let mut socket = platform
            .websocket(socket_request(&address, &[]))
            .await
            .unwrap();
        assert!(socket.receive().now_or_never().is_none());
        go.send(()).unwrap();
        let mut frames = Vec::new();
        let drain = async {
            while let Some(frame) = socket.receive().await.unwrap() {
                frames.push(frame);
            }
        };
        tokio::time::timeout(SOCKET_DEADLINE, drain)
            .await
            .expect("peer close did not end the stream within 30 s");
        let close = socket.close_info().expect("peer close status");
        assert_eq!((close.code, close.reason.as_str()), (1008, "viewer denied"));
        assert_eq!(socket.receive().await.unwrap(), None);
        frames
    };
    let (frames, ()) = tokio::join!(client, server);
    assert_eq!(
        frames,
        vec![
            t3_rpc::Frame::Text("one".into()),
            t3_rpc::Frame::Binary(vec![2])
        ]
    );
}

#[tokio::test]
async fn close_returns_within_its_timeout_when_the_peer_never_answers() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let (done, finished) = oneshot::channel::<()>();
    let server = async {
        let socket = accept(&listener, None).await;
        // Hold the TCP connection open without ever reading the close frame.
        let _ = finished.await;
        drop(socket);
    };
    let client = async {
        let mut socket = platform
            .websocket(socket_request(&address, &[]))
            .await
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), socket.close()).await;
        done.send(()).unwrap();
        closed
    };
    let (closed, ()) = tokio::join!(client, server);
    assert_eq!(
        closed.expect("close is bounded by the close timeout"),
        Ok(())
    );
}

#[tokio::test]
async fn a_server_choosing_an_unoffered_protocol_is_rejected() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let _socket = accept(&listener, Some("other")).await;
    };
    let (result, ()) = tokio::join!(
        platform.websocket(socket_request(&address, &["t3"])),
        server
    );
    match result {
        Err(PlatformError::SocketHandshakeClosed {
            close,
            http_status: None,
        }) => {
            assert_eq!(close, SocketClose::ABNORMAL);
        }
        Err(other) => panic!("unexpected error {other:?}"),
        Ok(_) => panic!("unoffered protocol accepted"),
    }
    let (listener, address) = bind().await;
    let server = async {
        let _socket = accept(&listener, Some("t3")).await;
    };
    let (result, ()) = tokio::join!(
        platform.websocket(socket_request(&address, &["t3"])),
        server
    );
    assert!(result.is_ok());
}

#[tokio::test]
async fn a_rejected_upgrade_does_not_leak_the_ticket_url() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_request(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(platform.websocket(socket_request(&address, &[])), server);
    match result {
        Err(error @ PlatformError::SocketHandshakeClosed { .. }) => {
            assert_eq!(
                error,
                PlatformError::SocketHandshakeClosed {
                    close: SocketClose {
                        code: 1006,
                        reason: String::new()
                    },
                    http_status: Some(401),
                }
            );
            assert!(!format!("{error:?} {error}").contains("secret"));
        }
        Err(other) => panic!("unexpected error {other:?}"),
        Ok(_) => panic!("upgrade should fail"),
    }
}

#[tokio::test]
async fn tcp_eof_without_a_close_frame_reports_abnormal_closure() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let mut socket = accept(&listener, None).await;
        socket.send(Message::text("last")).await.unwrap();
        drop(socket);
    };
    let client = async {
        let mut socket = platform
            .websocket(socket_request(&address, &[]))
            .await
            .unwrap();
        assert_eq!(
            socket.receive().await.unwrap(),
            Some(t3_rpc::Frame::Text("last".into()))
        );
        assert_eq!(socket.receive().await.unwrap(), None);
        assert_eq!(
            socket.close_info(),
            Some(&SocketClose {
                code: 1006,
                reason: String::new()
            })
        );
    };
    tokio::join!(client, server);
}

#[tokio::test]
async fn dpop_key_signs_verifiable_es256_and_persists_across_reopen() {
    let (platform, dir, secrets) = platform().await;
    let platform = Rc::new(platform);
    let jwk = platform.dpop_public_jwk().await.unwrap();
    let thumbprint = platform.dpop_thumbprint().await.unwrap().unwrap();
    // The client's own signer accepts the key and finds the thumbprints equal.
    let signer = t3_client::relay::PlatformDpopSigner::from_host(platform.clone())
        .await
        .unwrap();
    use t3_client::relay::DpopSigner;
    assert_eq!(signer.thumbprint().await.unwrap(), thumbprint);

    let message = b"header.payload".to_vec();
    let signature = platform.dpop_sign(message.clone()).await.unwrap();
    assert_eq!(signature.len(), 64);
    use base64::Engine;
    let decode = |v: &Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(v.as_str().unwrap())
            .unwrap()
    };
    let point = [vec![0x04], decode(&jwk["x"]), decode(&jwk["y"])].concat();
    let public =
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, point);
    public.verify(&message, &signature).unwrap();
    assert!(public.verify(b"tampered", &signature).is_err());
    assert!(jwk.get("d").is_none());

    drop(signer);
    drop(platform);
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(
        reopened.dpop_thumbprint().await.unwrap().unwrap(),
        thumbprint
    );
}

#[tokio::test]
async fn device_identity_is_a_persisted_uuid_and_desktop_sends_no_relay_device() {
    let (platform, dir, secrets) = platform().await;
    let id = platform.analytics_device_id().await.unwrap().unwrap();
    assert_eq!(id.len(), 36);
    assert_eq!(
        platform.analytics_device_id().await.unwrap(),
        Some(id.clone())
    );
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    assert_eq!(platform.relay_device_id().await.unwrap(), None);
    drop(platform);
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(reopened.analytics_device_id().await.unwrap(), Some(id));
}

struct Haptics;
impl HostExtension for Haptics {
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        async move {
            match action {
                HostAction::Haptic(_) => Ok(HostReply::Unit),
                other => Err(PlatformError::Unsupported(format!("{other:?}"))),
            }
        }
        .boxed_local()
    }
}

#[tokio::test]
async fn unanswerable_host_actions_are_typed_unsupported_or_go_to_the_shell_extension() {
    let (platform, _dir, _) = platform().await;
    for action in [
        HostAction::Haptic(Haptic::Selection),
        HostAction::NotificationPermission,
        HostAction::ReadResource {
            handle: "unclaimed".into(),
            max_bytes: 1024,
        },
        HostAction::CloudToken,
        HostAction::Registrations,
        HostAction::ClientPresentation,
    ] {
        let name = format!("{action:?}");
        match platform.host(action).await {
            Err(PlatformError::Unsupported(message)) => assert!(message.contains(&name)),
            other => panic!("{name}: {other:?}"),
        }
    }
    // Review L2: the host applies the client's one predicate for its surface, so a link the
    // client refuses is refused by the host too. Only refusals run here: an allowed link would
    // open a real browser.
    use t3_client::persistence::external_links::{ExternalUrlSurface, safe_external_url};
    assert_eq!(platform.external_url_surface(), ExternalUrlSurface::Desktop);
    for refused in [
        "file:///etc/passwd",
        "mailto:someone@example.com",
        "javascript:alert(1)",
        "zed://file/x",
    ] {
        assert!(safe_external_url(refused, ExternalUrlSurface::Desktop).is_none());
        assert!(
            matches!(
                platform.open_url(refused.into()).await,
                Err(PlatformError::InvalidData(_))
            ),
            "{refused}"
        );
        assert!(
            matches!(
                platform.host(HostAction::OpenUrl(refused.into())).await,
                Err(PlatformError::Denied(_))
            ),
            "{refused}"
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let mut configured = config(dir.path(), &secrets);
    configured.extension = Some(Rc::new(Haptics));
    configured.presentation = Some(serde_json::from_value(json!({"label": "Smoke"})).unwrap());
    let extended = NativePlatform::open(configured).await.unwrap();
    assert_eq!(extended.haptic(Haptic::Impact).await, Ok(()));
    let presentation = extended.client_presentation().await.unwrap();
    assert_eq!(presentation.label.map(|l| l.0), Some("Smoke".into()));
    assert!(matches!(
        extended.host(HostAction::StopAudio).await,
        Err(PlatformError::Unsupported(_))
    ));
}

#[tokio::test]
async fn legacy_storage_without_a_shell_source_is_unsupported() {
    let (platform, _dir, _) = platform().await;
    assert!(matches!(
        platform.list_legacy("mobile".into(), "secure".into()).await,
        Err(PlatformError::Unsupported(_))
    ));
}

/// How a saved key reads back: its bytes changed, or an error.
type Damage = fn(Vec<u8>) -> Result<Vec<u8>, t3_platform::SecretStoreError>;

/// A key store whose saved key reads back damaged, until something stores a new one.
struct DamagedSecrets {
    inner: Arc<EphemeralSecretStore>,
    damage: std::sync::Mutex<Option<Damage>>,
}
impl t3_platform::SecretKeyStore for DamagedSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        let loaded = self.inner.load(id)?;
        match (loaded, *self.damage.lock().unwrap()) {
            (Some(secret), Some(damage)) => {
                damage(secret.to_vec()).map(|s| Some(zeroize::Zeroizing::new(s)))
            }
            (loaded, _) => Ok(loaded),
        }
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.damage.lock().unwrap().take();
        self.inner.store(id, secret)
    }
}

#[tokio::test]
async fn an_unreadable_or_wrong_length_storage_key_is_replaced_instead_of_failing_every_launch() {
    // Platform review M1. A truncated Android wrapped key reads as `Corrupt`.
    let damages: [Damage; 2] = [
        |secret| Ok(secret[..16].to_vec()),
        |_| Err(t3_platform::SecretStoreError::Corrupt),
    ];
    for damage in damages {
        let (platform, dir, secrets) = platform().await;
        let secure = key("connection-credential", "c");
        platform
            .write(StorageArea::Secure, vec![put(&secure, b"token")])
            .await
            .unwrap();
        drop(platform);
        let damaged = DamagedSecrets {
            inner: secrets.clone(),
            damage: std::sync::Mutex::new(Some(damage)),
        };
        let mut config = config(dir.path(), &secrets);
        config.secrets = Box::new(damaged);
        let reopened = NativePlatform::open(config)
            .await
            .expect("opens with a new key");
        let report = reopened.open_report();
        assert_eq!(report.retained_secure_records, 1);
        assert_eq!(report.discarded_secure_records, 0);
        assert!(report.replaced_unreadable_key);
        assert_eq!(
            reopened
                .get(StorageArea::Secure, secure.clone())
                .await
                .unwrap(),
            None
        );
        reopened
            .write(StorageArea::Secure, vec![put(&secure, b"new")])
            .await
            .unwrap();
        assert_eq!(
            reopened
                .get(StorageArea::Secure, secure)
                .await
                .unwrap()
                .as_deref(),
            Some(&b"new"[..])
        );
    }
}

#[tokio::test]
async fn a_file_that_is_not_a_database_is_moved_aside_and_storage_starts_afresh() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    std::fs::write(
        dir.path().join("client-storage.sqlite"),
        b"this is not sqlite at all",
    )
    .unwrap();
    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .expect("opens a fresh database");
    assert!(platform.open_report().recreated_database);
    let aside: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .collect();
    assert_eq!(aside.len(), 1, "the damaged file is kept for diagnosis");
    assert_eq!(
        std::fs::read(aside[0].path()).unwrap(),
        b"this is not sqlite at all"
    );
    let ordinary = key("thread", "t");
    platform
        .write(StorageArea::Ordinary, vec![put(&ordinary, b"x")])
        .await
        .unwrap();
    assert_eq!(
        platform
            .get(StorageArea::Ordinary, ordinary.clone())
            .await
            .unwrap()
            .as_deref(),
        Some(&b"x"[..])
    );
    drop(platform);
    // Re-review N6: the next launch deletes the reported copy, sealed rows and all.
    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert!(!platform.open_report().recreated_database);
    let aside = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"))
        .count();
    assert_eq!(aside, 0);
    assert!(
        platform
            .get(StorageArea::Ordinary, ordinary)
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn damage_past_the_file_header_is_moved_aside_too() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    {
        let platform = NativePlatform::open(config(dir.path(), &secrets))
            .await
            .unwrap();
        let writes = (0..200)
            .map(|index| put(&key("thread", &format!("t{index}")), &[7_u8; 1024]))
            .collect();
        platform.write(StorageArea::Ordinary, writes).await.unwrap();
    }
    let path = dir.path().join("client-storage.sqlite");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    // Page 1 (the header and schema) stays valid; the tables' root pages after it do not.
    let mut bytes = std::fs::read(&path).unwrap();
    let page = 4096;
    assert!(bytes.len() > page * 8, "{}", bytes.len());
    bytes[page..page * 4].fill(0xA5);
    std::fs::write(&path, bytes).unwrap();

    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .expect("opens a fresh database");
    assert!(platform.open_report().recreated_database);
    assert_eq!(
        platform
            .list(StorageArea::Ordinary, "thread".into())
            .await
            .unwrap()
            .len(),
        0
    );
}

/// A key store that fails once with `Unavailable`, or reports its key unreadable once.
struct FlakySecrets {
    inner: Arc<EphemeralSecretStore>,
    unavailable_once: std::sync::atomic::AtomicBool,
    /// Reads that report the key unreadable before it reads again.
    corrupt_reads: std::sync::atomic::AtomicUsize,
}
impl t3_platform::SecretKeyStore for FlakySecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        use std::sync::atomic::Ordering::SeqCst;
        if self.unavailable_once.swap(false, SeqCst) {
            return Err(t3_platform::SecretStoreError::Unavailable(
                "keystore busy".into(),
            ));
        }
        if self
            .corrupt_reads
            .try_update(SeqCst, SeqCst, |left| left.checked_sub(1))
            .is_ok()
        {
            return Err(t3_platform::SecretStoreError::Corrupt);
        }
        self.inner.load(id)
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.inner.store(id, secret)
    }
    fn delete(&self, id: &str) -> Result<(), t3_platform::SecretStoreError> {
        self.inner.delete(id)
    }
}

#[tokio::test]
async fn a_key_store_that_is_unavailable_once_keeps_every_record_for_the_next_open() {
    // Re-review N1: a temporary Keystore failure must not discard saved credentials.
    let (platform, dir, secrets) = platform().await;
    let secure = key("connection-credential", "c");
    platform
        .write(StorageArea::Secure, vec![put(&secure, b"token")])
        .await
        .unwrap();
    drop(platform);
    let mut flaky = config(dir.path(), &secrets);
    flaky.secrets = Box::new(FlakySecrets {
        inner: secrets.clone(),
        unavailable_once: true.into(),
        corrupt_reads: 0.into(),
    });
    assert!(
        NativePlatform::open(flaky).await.is_err(),
        "a temporary failure fails this launch"
    );
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(reopened.open_report().discarded_secure_records, 0);
    assert_eq!(
        reopened
            .get(StorageArea::Secure, secure)
            .await
            .unwrap()
            .as_deref(),
        Some(&b"token"[..])
    );
}

#[tokio::test]
async fn an_unreadable_key_keeps_its_records_until_it_reads_again() {
    // Second re-review A2/C1: a misread key (a transient Keystore error classed as permanent)
    // must not cost the records; its entry is never overwritten, and its rows come back.
    let (platform, dir, secrets) = platform().await;
    let secure = key("connection-credential", "c");
    platform
        .write(StorageArea::Secure, vec![put(&secure, b"token")])
        .await
        .unwrap();
    drop(platform);
    let mut damaged = config(dir.path(), &secrets);
    damaged.secrets = Box::new(FlakySecrets {
        inner: secrets.clone(),
        unavailable_once: false.into(),
        corrupt_reads: 2.into(),
    });
    let rekeyed = NativePlatform::open(damaged).await.unwrap();
    let report = rekeyed.open_report();
    assert!(report.replaced_unreadable_key);
    assert_eq!(report.retained_secure_records, 1);
    assert_eq!(report.discarded_secure_records, 0);
    assert_eq!(
        rekeyed
            .get(StorageArea::Secure, secure.clone())
            .await
            .unwrap(),
        None
    );
    drop(rekeyed);
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(reopened.open_report().recovered_secure_records, 1);
    assert_eq!(
        reopened
            .get(StorageArea::Secure, secure)
            .await
            .unwrap()
            .as_deref(),
        Some(&b"token"[..])
    );
}

/// Hides the keys it is told to, as a roaming credential or a locked collection does.
struct HidingSecrets {
    inner: Arc<EphemeralSecretStore>,
    hidden: Arc<std::sync::Mutex<Vec<String>>>,
    deleted: Arc<std::sync::Mutex<Vec<String>>>,
}
impl t3_platform::SecretKeyStore for HidingSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        if self
            .hidden
            .lock()
            .unwrap()
            .iter()
            .any(|hidden| hidden == id)
        {
            return Ok(None);
        }
        self.inner.load(id)
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.inner.store(id, secret)
    }
    fn delete(&self, id: &str) -> Result<(), t3_platform::SecretStoreError> {
        self.deleted.lock().unwrap().push(id.to_owned());
        self.inner.delete(id)
    }
}

#[tokio::test]
async fn a_missing_key_keeps_its_records_for_when_it_returns() {
    // Second re-review C1: a key that is missing now (a roaming credential, a collection still
    // unlocking) is not proof it is gone; its records wait under a new key's id.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let hidden = Arc::new(std::sync::Mutex::new(Vec::new()));
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let hiding = || -> NativeConfig {
        let mut config = config(dir.path(), &secrets);
        config.secrets = Box::new(HidingSecrets {
            inner: secrets.clone(),
            hidden: hidden.clone(),
            deleted: deleted.clone(),
        });
        config
    };
    let secure = key("connection-credential", "c");
    let platform = NativePlatform::open(hiding()).await.unwrap();
    platform
        .write(StorageArea::Secure, vec![put(&secure, b"token")])
        .await
        .unwrap();
    drop(platform);
    let first_id = {
        let connection =
            rusqlite::Connection::open(dir.path().join("client-storage.sqlite")).unwrap();
        connection
            .query_row(
                "SELECT value FROM meta WHERE name = 'secure-key-id'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    hidden.lock().unwrap().push(first_id.clone());
    let while_missing = NativePlatform::open(hiding()).await.unwrap();
    assert_eq!(while_missing.open_report().retained_secure_records, 1);
    assert_eq!(
        while_missing
            .get(StorageArea::Secure, secure.clone())
            .await
            .unwrap(),
        None
    );
    let newer = key("connection-credential", "d");
    while_missing
        .write(StorageArea::Secure, vec![put(&newer, b"newer")])
        .await
        .unwrap();
    drop(while_missing);
    assert!(
        t3_platform::SecretKeyStore::load(&*secrets, &first_id)
            .unwrap()
            .is_some(),
        "never overwritten"
    );
    hidden.lock().unwrap().clear();
    let returned = NativePlatform::open(hiding()).await.unwrap();
    assert_eq!(returned.open_report().recovered_secure_records, 1);
    for (record, value) in [(secure, &b"token"[..]), (newer, &b"newer"[..])] {
        assert_eq!(
            returned
                .get(StorageArea::Secure, record)
                .await
                .unwrap()
                .as_deref(),
            Some(value)
        );
    }
    assert_eq!(
        *deleted.lock().unwrap(),
        vec![first_id],
        "the recovered entry goes"
    );
}

/// A key store whose existing keys read as temporarily unavailable while failing, as a
/// corrupted Keystore entry does; a key stored after that reads normally.
struct UnavailableSecrets {
    inner: Arc<EphemeralSecretStore>,
    stored: Arc<std::sync::Mutex<Vec<String>>>,
    failing: Arc<std::sync::Mutex<Vec<String>>>,
}
impl t3_platform::SecretKeyStore for UnavailableSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        if self
            .failing
            .lock()
            .unwrap()
            .iter()
            .any(|failing| failing == id)
        {
            return Err(t3_platform::SecretStoreError::Unavailable(
                "keystore error".into(),
            ));
        }
        self.inner.load(id)
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.stored.lock().unwrap().push(id.to_owned());
        self.inner.store(id, secret)
    }
    fn delete(&self, id: &str) -> Result<(), t3_platform::SecretStoreError> {
        self.inner.delete(id)
    }
}

#[tokio::test]
async fn a_key_that_fails_three_launches_running_is_replaced_and_its_records_kept() {
    // Coordinator, round 6: a corrupted Android key below API 33 arrives as a keystore error,
    // which counts as temporary; without a bound that user never gets storage back.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let stored = Arc::new(std::sync::Mutex::new(Vec::new()));
    let failing = Arc::new(std::sync::Mutex::new(Vec::new()));
    let open = || {
        let mut config = config(dir.path(), &secrets);
        config.secrets = Box::new(UnavailableSecrets {
            inner: secrets.clone(),
            stored: stored.clone(),
            failing: failing.clone(),
        });
        NativePlatform::open(config)
    };
    let fail = |on: bool| {
        *failing.lock().unwrap() = if on {
            stored.lock().unwrap().clone()
        } else {
            Vec::new()
        };
    };
    let secure = key("connection-credential", "c");
    let platform = open().await.unwrap();
    platform
        .write(StorageArea::Secure, vec![put(&secure, b"token")])
        .await
        .unwrap();
    drop(platform);
    // Two failing launches, then one that reads the key: the count starts again.
    fail(true);
    assert!(open().await.is_err());
    assert!(open().await.is_err());
    fail(false);
    let read = open().await.unwrap();
    assert_eq!(read.open_report().retained_secure_records, 0);
    drop(read);
    // Two failing launches stay unavailable and keep the key and its records.
    fail(true);
    assert!(open().await.is_err());
    assert!(open().await.is_err());
    // The third replaces the key under a new id and keeps the records aside.
    let replaced = open().await.unwrap();
    let report = replaced.open_report();
    assert!(report.replaced_unreadable_key);
    assert_eq!(report.retained_secure_records, 1);
    assert_eq!(
        replaced
            .get(StorageArea::Secure, secure.clone())
            .await
            .unwrap(),
        None
    );
    drop(replaced);
    // When the old key reads again, its records come back.
    fail(false);
    let recovered = open().await.unwrap();
    assert_eq!(recovered.open_report().recovered_secure_records, 1);
    assert_eq!(
        recovered
            .get(StorageArea::Secure, secure)
            .await
            .unwrap()
            .as_deref(),
        Some(&b"token"[..])
    );
}

#[tokio::test]
async fn two_instances_opening_a_new_directory_share_one_key() {
    // Second re-review A4: both read "no key" unlocked; only one may create it.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let reads = Arc::new(std::sync::Barrier::new(2));
    let opened = Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = ["a", "b"]
        .into_iter()
        .map(|name| {
            let (dir, secrets) = (dir.path().to_owned(), secrets.clone());
            let (reads, opened) = (reads.clone(), opened.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let mut config = config(&dir, &secrets);
                    config.secrets = Box::new(BarrierSecrets {
                        inner: secrets.clone(),
                        first_read: Some(reads).into(),
                    });
                    let platform = NativePlatform::open(config).await.unwrap();
                    opened.wait();
                    platform
                        .write(
                            StorageArea::Secure,
                            vec![put(&key("connection-credential", name), name.as_bytes())],
                        )
                        .await
                        .unwrap();
                });
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    for name in ["a", "b"] {
        assert_eq!(
            platform
                .get(StorageArea::Secure, key("connection-credential", name))
                .await
                .unwrap()
                .as_deref(),
            Some(name.as_bytes()),
            "{name}'s credential"
        );
    }
}

/// Holds each instance's first key read until both have read, as two instances started together.
struct BarrierSecrets {
    inner: Arc<EphemeralSecretStore>,
    first_read: std::sync::Mutex<Option<Arc<std::sync::Barrier>>>,
}
impl t3_platform::SecretKeyStore for BarrierSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        let loaded = self.inner.load(id);
        if let Some(barrier) = self.first_read.lock().unwrap().take() {
            barrier.wait();
        }
        loaded
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.inner.store(id, secret)
    }
}

#[tokio::test]
async fn a_leftover_that_cannot_be_deleted_does_not_stop_the_open() {
    // Second re-review C3: a directory of that name, or a file another program holds.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    std::fs::create_dir(dir.path().join("client-storage.sqlite.corrupt-1")).unwrap();
    assert!(
        NativePlatform::open(config(dir.path(), &secrets))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn deleting_a_moved_aside_database_deletes_its_key_too() {
    // Second re-review N6: each recreate otherwise leaves one more entry in the OS store.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let deleted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tracked = || -> NativeConfig {
        let mut config = config(dir.path(), &secrets);
        config.secrets = Box::new(HidingSecrets {
            inner: secrets.clone(),
            hidden: Default::default(),
            deleted: deleted.clone(),
        });
        config
    };
    let platform = NativePlatform::open(tracked()).await.unwrap();
    let writes = (0..200)
        .map(|index| put(&key("thread", &format!("t{index}")), &[7_u8; 1024]))
        .collect();
    platform.write(StorageArea::Ordinary, writes).await.unwrap();
    drop(platform);
    let path = dir.path().join("client-storage.sqlite");
    let old_id = {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        connection
            .query_row(
                "SELECT value FROM meta WHERE name = 'secure-key-id'",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap()
    };
    // Damage the records' pages at the end of the file; the key id stays readable.
    let mut bytes = std::fs::read(&path).unwrap();
    let length = bytes.len();
    bytes[length - 4096 * 4..].fill(0xA5);
    std::fs::write(&path, bytes).unwrap();
    let recreated = NativePlatform::open(tracked()).await.unwrap();
    assert!(recreated.open_report().recreated_database);
    assert!(
        deleted.lock().unwrap().is_empty(),
        "kept while its copy exists"
    );
    drop(recreated);
    drop(NativePlatform::open(tracked()).await.unwrap());
    assert_eq!(*deleted.lock().unwrap(), vec![old_id]);
}

#[tokio::test]
async fn the_app_location_starts_at_the_launch_link_and_follows_opened_links_and_navigation() {
    use t3_client::{navigation::AppUrlRequest, platform::AppUrlChangeKind};
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let mut launched = config(dir.path(), &secrets);
    launched.launch_url = Some("t3code-dev://new".into());
    let platform = NativePlatform::open(launched).await.unwrap();
    assert_eq!(
        platform.app_url().await.unwrap().as_deref(),
        Some("t3code-dev://new")
    );
    let mut locations = platform.app_url_changes();
    let initial = locations.next().await.unwrap().unwrap();
    assert_eq!(initial.snapshot.path, "/new");
    assert_eq!(initial.kind, AppUrlChangeKind::Current);
    let mut events = platform.events();
    platform
        .open_link("t3code://pair?pairingUrl=https%3A%2F%2Fhost.test%2Fpair%23token%3Dabc".into());
    let opened = locations.next().await.unwrap().unwrap();
    assert_eq!(opened.snapshot.path, "/pair");
    assert_eq!(opened.kind, AppUrlChangeKind::Push);
    let Some(PlatformEvent::OpenedLink(link)) = events.next().await else {
        panic!("the link is announced");
    };
    assert_eq!(
        t3_client::connection::pairing_link(&link)
            .unwrap()
            .pairing_url
            .as_deref(),
        Some("https://host.test/pair#token=abc")
    );
    platform
        .navigate_app_url(AppUrlRequest::Go(-1))
        .await
        .unwrap();
    let back = locations.next().await.unwrap().unwrap();
    assert_eq!(back.snapshot.path, "/new");
    assert_eq!(back.kind, AppUrlChangeKind::Traverse);
    assert!(back.snapshot.can_go_forward && !back.snapshot.can_go_back);
}

const PROMPT_ROUTES: &[(&str, Option<&str>)] = &[
    ("t3code-dev://settings/general", None),
    ("t3code-dev://other/path", None),
    ("t3code-dev://new?prompt=hello", Some("/new?prompt=hello")),
    ("t3code-dev://threads/env/thread", Some("/env/thread")),
];

#[tokio::test]
async fn native_prompt_routes_validate_cold_launch() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    for &(link, expected) in PROMPT_ROUTES {
        let mut launch = config(dir.path(), &secrets);
        launch.launch_url = Some(link.to_owned());
        let platform = NativePlatform::open(launch).await.unwrap();
        let mut history = platform.app_url_changes();
        assert_eq!(
            history.next().await.unwrap().unwrap().snapshot.path,
            expected.unwrap_or("/")
        );
        assert_eq!(
            platform.app_url().await.unwrap().is_some(),
            expected.is_some()
        );
    }
}

#[tokio::test]
async fn native_prompt_routes_validate_warm_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let platform = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    let mut history = platform.app_url_changes();
    assert_eq!(history.next().await.unwrap().unwrap().snapshot.path, "/");
    let mut events = platform.events();
    for &(link, expected) in PROMPT_ROUTES {
        platform.open_prompt_link(link.to_owned());
        if let Some(path) = expected {
            assert_eq!(history.next().await.unwrap().unwrap().snapshot.path, path);
            assert!(matches!(
                events.next().await,
                Some(PlatformEvent::OpenedLink(_))
            ));
        } else {
            assert!(history.next().now_or_never().is_none());
            assert!(events.next().now_or_never().is_none());
        }
    }
}

#[tokio::test]
async fn a_cold_pairing_launch_exposes_only_the_stripped_address_and_pair_route() {
    let dir = tempfile::tempdir().unwrap();
    let mut launch = config(dir.path(), &Arc::new(EphemeralSecretStore::default()));
    launch.launch_url = Some(
        "t3code-dev://pair?pairingUrl=https%3A%2F%2Fexample.test%2Fpair%23token%3Dfixture".into(),
    );
    let platform = NativePlatform::open(launch).await.unwrap();
    assert_eq!(
        platform.app_url().await.unwrap().as_deref(),
        Some("t3code-dev://pair")
    );
    assert_eq!(
        platform
            .app_url_changes()
            .next()
            .await
            .unwrap()
            .unwrap()
            .snapshot
            .path,
        "/pair"
    );
}

/// Records every key id it is asked to store; the first `store` fails, as a declined keychain
/// prompt or a crash does, and every `store` can probe the database lock.
struct RecordingSecrets {
    inner: Arc<EphemeralSecretStore>,
    stored_ids: Arc<std::sync::Mutex<Vec<String>>>,
    fail_first_store: std::sync::atomic::AtomicBool,
    database: Option<std::path::PathBuf>,
    lock_free: Arc<std::sync::Mutex<Option<bool>>>,
}
impl t3_platform::SecretKeyStore for RecordingSecrets {
    fn load(
        &self,
        id: &str,
    ) -> Result<Option<zeroize::Zeroizing<Vec<u8>>>, t3_platform::SecretStoreError> {
        // The first read of each open: another process taking the write lock while the OS
        // store may be prompting.
        if let Some(path) = &self.database
            && self.lock_free.lock().unwrap().is_none()
        {
            let other = rusqlite::Connection::open(path).unwrap();
            other.busy_timeout(Duration::from_millis(0)).unwrap();
            let free = other.execute_batch("BEGIN IMMEDIATE; COMMIT;").is_ok();
            *self.lock_free.lock().unwrap() = Some(free);
        }
        self.inner.load(id)
    }
    fn store(&self, id: &str, secret: &[u8]) -> Result<(), t3_platform::SecretStoreError> {
        self.stored_ids.lock().unwrap().push(id.to_owned());
        if self
            .fail_first_store
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(t3_platform::SecretStoreError::Unavailable(
                "prompt declined".into(),
            ));
        }
        self.inner.store(id, secret)
    }
}

#[tokio::test]
async fn a_failed_first_open_reuses_its_key_id_and_the_os_store_is_read_without_the_database_lock()
{
    // L7: the key id is committed before the secret is stored, and no prompt holds the lock.
    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let stored_ids = Arc::new(std::sync::Mutex::new(Vec::new()));
    let lock_free = Arc::new(std::sync::Mutex::new(None));
    let recording = |fail| RecordingSecrets {
        inner: secrets.clone(),
        stored_ids: stored_ids.clone(),
        fail_first_store: std::sync::atomic::AtomicBool::new(fail),
        database: Some(dir.path().join("client-storage.sqlite")),
        lock_free: lock_free.clone(),
    };
    let mut first = config(dir.path(), &secrets);
    first.secrets = Box::new(recording(true));
    assert!(NativePlatform::open(first).await.is_err());
    assert_eq!(
        *lock_free.lock().unwrap(),
        Some(true),
        "no write lock while the OS store is read"
    );
    let mut second = config(dir.path(), &secrets);
    second.secrets = Box::new(recording(false));
    let platform = NativePlatform::open(second).await.unwrap();
    let ids = stored_ids.lock().unwrap().clone();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1], "the same key id, so no orphaned OS entry");
    let secure = key("connection-credential", "c");
    platform
        .write(StorageArea::Secure, vec![put(&secure, b"token")])
        .await
        .unwrap();
    drop(platform);
    // A later open with the same key keeps the records (the stored fingerprint matches).
    let reopened = NativePlatform::open(config(dir.path(), &secrets))
        .await
        .unwrap();
    assert_eq!(reopened.open_report().discarded_secure_records, 0);
    assert!(
        reopened
            .get(StorageArea::Secure, secure)
            .await
            .unwrap()
            .is_some()
    );
}

/// A loopback HTTPS server whose certificate chains to a CA made for this test only.
async fn tls_server() -> (String, Vec<u8>, tokio::task::JoinHandle<()>) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.distinguished_name
        .push(rcgen::DnType::CommonName, "t3 platform test CA");
    ca.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    let ca_der = ca.self_signed(&ca_key).unwrap().der().to_vec();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let server_key = rcgen::KeyPair::generate().unwrap();
    let mut leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    leaf.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf = leaf.signed_by(&server_key, &issuer).unwrap();
    let server = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(
        vec![leaf.der().clone()],
        rustls::pki_types::PrivateKeyDer::Pkcs8(server_key.serialize_der().into()),
    )
    .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
    let (listener, address) = bind().await;
    let serve = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            // A client that does not trust the chain aborts the handshake; take the next one.
            let Ok(mut stream) = acceptor.accept(stream).await else {
                continue;
            };
            let mut head = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0, "client closed before sending a request");
                head.extend_from_slice(&chunk[..read]);
            }
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\ntrusted",
                )
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    (format!("https://{address}/"), ca_der, serve)
}

#[tokio::test]
async fn https_trusts_a_deployment_ca_only_when_it_is_configured() {
    let (url, ca, serve) = tls_server().await;
    let get = |url: &str| HttpRequest {
        method: "GET".into(),
        url: url.to_owned(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        credentials: Credentials::Omit,
        max_response_bytes: 1024,
    };

    // Neither the OS store nor the Mozilla roots know this CA.
    let (untrusting, _dir, _) = platform().await;
    let refused = untrusting.http(get(&url)).await;
    assert!(
        matches!(refused, Err(PlatformError::Network(_))),
        "{refused:?}"
    );

    let dir = tempfile::tempdir().unwrap();
    let secrets = Arc::new(EphemeralSecretStore::default());
    let mut trusting = config(dir.path(), &secrets);
    trusting.extra_roots = vec![ca];
    let trusting = NativePlatform::open(trusting).await.unwrap();
    let response = trusting.http(get(&url)).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, b"trusted");
    serve.abort();
}

#[tokio::test]
async fn preview_socket_ingress_rejects_oversized_control_messages() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let (observed_limit, observed) = oneshot::channel();
    let server = async {
        let mut socket = accept(&listener, None).await;
        socket
            .send(Message::text("é".repeat(128 * 1024)))
            .await
            .unwrap();
        socket
            .send(Message::text("é".repeat(128 * 1024 + 1)))
            .await
            .unwrap();
        let close = tokio::time::timeout(SOCKET_DEADLINE, socket.next())
            .await
            .expect("limit close did not reach the peer within 30 s");
        assert!(
            matches!(close, Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Size)
        );
        observed_limit.send(()).unwrap();
    };
    let client = async {
        let mut request = socket_request(&address, &[]);
        request.url = format!("ws://{address}/api/preview-stream/ws?threadId=thread");
        let mut socket = platform.websocket(request).await.unwrap();
        assert!(matches!(
            socket.receive().await,
            Ok(Some(t3_rpc::Frame::Text(_)))
        ));
        assert!(matches!(
            socket.receive().await,
            Err(PlatformError::TooLarge)
        ));
        assert_eq!(socket.receive().await.unwrap(), None);
        observed.await.unwrap();
        socket.close().await.unwrap();
    };
    tokio::join!(client, server);
}

#[tokio::test]
async fn preview_socket_rejects_oversized_frames_and_fragmented_messages() {
    let (platform, _dir, _) = platform().await;
    const MAX: usize = 12 * 1024 * 1024;
    for messages in [
        vec![Message::binary(vec![0; MAX + 1])],
        vec![
            Message::Frame(WireFrame::message(
                vec![0; MAX / 2],
                OpCode::Data(Data::Binary),
                false,
            )),
            Message::Frame(WireFrame::message(
                vec![0; MAX / 2 + 1],
                OpCode::Data(Data::Continue),
                true,
            )),
        ],
    ] {
        let (listener, address) = bind().await;
        let server = async {
            let mut socket = accept(&listener, None).await;
            for message in messages {
                if socket.send(message).await.is_err() {
                    break;
                }
            }
        };
        let client = async {
            let mut request = socket_request(&address, &[]);
            request.url = format!("ws://{address}/api/preview-stream/ws");
            let mut socket = platform.websocket(request).await.unwrap();
            assert!(matches!(
                socket.receive().await,
                Err(PlatformError::TooLarge)
            ));
            assert_eq!(socket.receive().await.unwrap(), None);
        };
        tokio::join!(client, server);
    }
}

/// The device hub's input socket carries only control messages (`MAX_CONTROL_BYTES`).
const DEVICE_HUB_LIMIT: usize = 64 * 1024;

fn device_hub_request(address: &str) -> SocketRequest {
    SocketRequest {
        url: format!(
            "ws://{address}/api/device-hub/vendor/serve-emu/ws?device=emulator-5554&video=0&wsTicket=secret"
        ),
        protocols: Vec::new(),
    }
}

#[tokio::test]
async fn device_hub_socket_accepts_control_messages_up_to_its_limit() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let server = async {
        let mut socket = accept(&listener, None).await;
        socket
            .send(Message::binary(vec![7; DEVICE_HUB_LIMIT]))
            .await
            .unwrap();
        socket
            .send(Message::text("é".repeat(DEVICE_HUB_LIMIT / 2)))
            .await
            .unwrap();
        // A message split over frames counts as a whole, and this one fits exactly.
        for (bytes, opcode, last) in [
            (DEVICE_HUB_LIMIT / 2, Data::Binary, false),
            (DEVICE_HUB_LIMIT / 2, Data::Continue, true),
        ] {
            socket
                .send(Message::Frame(WireFrame::message(
                    vec![1; bytes],
                    OpCode::Data(opcode),
                    last,
                )))
                .await
                .unwrap();
        }
        socket.close(None).await.unwrap();
    };
    let client = async {
        let mut socket = platform
            .websocket(device_hub_request(&address))
            .await
            .unwrap();
        assert_eq!(
            socket.receive().await.unwrap(),
            Some(t3_rpc::Frame::Binary(vec![7; DEVICE_HUB_LIMIT]))
        );
        assert_eq!(
            socket.receive().await.unwrap(),
            Some(t3_rpc::Frame::Text("é".repeat(DEVICE_HUB_LIMIT / 2)))
        );
        assert_eq!(
            socket.receive().await.unwrap(),
            Some(t3_rpc::Frame::Binary(vec![1; DEVICE_HUB_LIMIT]))
        );
        assert_eq!(socket.receive().await.unwrap(), None);
    };
    tokio::join!(client, server);
}

#[tokio::test]
async fn device_hub_socket_refuses_a_message_one_byte_over_its_limit() {
    let (platform, _dir, _) = platform().await;
    for messages in [
        vec![Message::binary(vec![0; DEVICE_HUB_LIMIT + 1])],
        vec![Message::text("é".repeat(DEVICE_HUB_LIMIT / 2) + "a")],
        vec![
            Message::Frame(WireFrame::message(
                vec![0; DEVICE_HUB_LIMIT / 2],
                OpCode::Data(Data::Binary),
                false,
            )),
            Message::Frame(WireFrame::message(
                vec![0; DEVICE_HUB_LIMIT / 2 + 1],
                OpCode::Data(Data::Continue),
                true,
            )),
        ],
    ] {
        let (listener, address) = bind().await;
        let server = async {
            let mut socket = accept(&listener, None).await;
            for message in messages {
                if socket.send(message).await.is_err() {
                    break;
                }
            }
            let close = tokio::time::timeout(SOCKET_DEADLINE, socket.next())
                .await
                .expect("the limit close did not reach the hub within 30 s");
            assert!(
                matches!(&close, Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Size),
                "{close:?}"
            );
        };
        let client = async {
            let mut socket = platform
                .websocket(device_hub_request(&address))
                .await
                .unwrap();
            assert!(matches!(
                socket.receive().await,
                Err(PlatformError::TooLarge)
            ));
            assert_eq!(socket.receive().await.unwrap(), None);
        };
        tokio::join!(client, server);
    }
}

/// The frame header alone announces the size, so the socket refuses it before the payload
/// arrives: nothing past the limit is read or buffered.
#[tokio::test]
async fn device_hub_socket_refuses_an_oversized_frame_from_its_header() {
    let (platform, _dir, _) = platform().await;
    let (listener, address) = bind().await;
    let (done, finished) = oneshot::channel::<()>();
    let server = async {
        let mut socket = accept(&listener, None).await;
        // FIN + binary, 64-bit length = limit + 1, then no payload at all.
        let mut header = vec![0x82, 127];
        header.extend_from_slice(&(DEVICE_HUB_LIMIT as u64 + 1).to_be_bytes());
        socket.get_mut().write_all(&header).await.unwrap();
        socket.get_mut().flush().await.unwrap();
        // Hold the connection open until the client has decided.
        let _ = finished.await;
    };
    let client = async {
        let mut socket = platform
            .websocket(device_hub_request(&address))
            .await
            .unwrap();
        let first = tokio::time::timeout(SOCKET_DEADLINE, socket.receive())
            .await
            .expect("the oversized header was not refused within 30 s");
        assert!(matches!(first, Err(PlatformError::TooLarge)), "{first:?}");
        done.send(()).unwrap();
    };
    tokio::join!(client, server);
}

/// Only the device hub's routes get the control limit. The RPC socket and a lookalike path keep
/// the RPC transport limit, and the preview stream keeps its own.
#[tokio::test]
async fn other_socket_routes_keep_their_limits() {
    let (platform, _dir, _) = platform().await;
    for (path, bytes) in [
        ("/ws?wsTicket=secret", DEVICE_HUB_LIMIT + 1),
        ("/api/device-hubs/ws", DEVICE_HUB_LIMIT + 1),
        ("/api/preview-stream/ws", 12 * 1024 * 1024),
    ] {
        let (listener, address) = bind().await;
        let server = async {
            let mut socket = accept(&listener, None).await;
            socket.send(Message::binary(vec![3; bytes])).await.unwrap();
            socket.close(None).await.unwrap();
        };
        let client = async {
            let mut socket = platform
                .websocket(SocketRequest {
                    url: format!("ws://{address}{path}"),
                    protocols: Vec::new(),
                })
                .await
                .unwrap();
            assert_eq!(
                socket.receive().await.unwrap(),
                Some(t3_rpc::Frame::Binary(vec![3; bytes])),
                "{path}"
            );
        };
        tokio::join!(client, server);
    }
}
