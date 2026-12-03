//! Voice key saves through the real native host against a loopback environment: the HTTP
//! answers are written byte for byte, so a real `204 No Content` arrives with no body.
#![cfg(not(target_arch = "wasm32"))]
#![allow(clippy::unwrap_used)]

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use t3_client::{
    ClientError, ClientStore,
    composition::{ClientRuntime, Spawner},
    connection::PairingInput,
    types::EnvironmentId,
    voice::settings::fixed_cloud_destination,
};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    settings::VoiceTranscriptionDestinationMember2Provider as Fixed,
    settings_secret_value::SettingsSecretValue, speech::CloudSpeechProvider,
};
use t3_platform::{EphemeralSecretStore, NativeConfig, NativePlatform, Timeouts};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_tungstenite::tungstenite::{
    Message,
    handshake::server::{Request as Upgrade, Response as UpgradeResponse},
    http::HeaderValue,
};

const KEY: &str = "fixture-only-native-voice-key-51c0";
const TOKEN: &str = "fixture-only-native-bearer";

/// Every log line the host and client write during the test.
struct Lines(Mutex<Vec<String>>);
impl log::Log for Lines {
    fn enabled(&self, _: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        self.0.lock().unwrap().push(format!("{}", record.args()));
    }
    fn flush(&self) {}
}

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

#[derive(Clone, Copy, Debug)]
enum KeyAnswer {
    NoContent,
    /// `200` with a JSON `null` body: not the declared `204`.
    JsonNull,
    Redirect,
    Drop,
}

async fn read_request(stream: &mut TcpStream) -> (String, String, Vec<u8>) {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let head = loop {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            return Default::default();
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let text = String::from_utf8(buffer[..head].to_vec()).unwrap();
    let mut first = text.lines().next().unwrap_or_default().split_whitespace();
    let method = first.next().unwrap_or_default().to_owned();
    let path = first.next().unwrap_or_default().to_owned();
    let length = text
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .map(|value| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut body = buffer[head..].to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).await.unwrap();
        if read == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..read]);
    }
    (method, path, body)
}

async fn write_json(stream: &mut TcpStream, body: Value) {
    let bytes = serde_json::to_vec(&body).unwrap();
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&bytes).await.unwrap();
}

fn server_config() -> Value {
    let mut config: Value = serde_json::from_str(
        include_str!("../../../fixtures/samples/ServerConfig.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    config["environment"]["environmentId"] = json!("native-env");
    config["environment"]["label"] = json!("Native");
    config["environment"]["capabilities"]["voiceTranscription"] = json!(true);
    config["environment"]["capabilities"]["cloudVoiceTranscription"] = json!(true);
    config
}

/// Answers the client's RPC socket with a configured, empty environment.
#[allow(
    clippy::result_large_err,
    reason = "the handshake callback's error type is tungstenite's"
)]
async fn serve_socket(stream: TcpStream) {
    let mut socket = tokio_tungstenite::accept_hdr_async(
        stream,
        |request: &Upgrade, mut response: UpgradeResponse| {
            if request.headers().contains_key("sec-websocket-protocol") {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    HeaderValue::from_static("t3.rpc.v1"),
                );
            }
            Ok(response)
        },
    )
    .await
    .unwrap();
    let config = server_config();
    while let Some(Ok(Message::Text(text))) = socket.next().await {
        let Ok(frame) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if frame["_tag"] == "Ping" {
            let _ = socket
                .send(Message::Text(json!({"_tag":"Pong"}).to_string().into()))
                .await;
            continue;
        }
        if frame["_tag"] != "Request" {
            continue;
        }
        let id = frame["id"].clone();
        let reply = match frame["tag"].as_str().unwrap_or_default() {
            "server.getConfig" => {
                json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":config}})
            }
            "server.probe" => {
                json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Success","value":{}}})
            }
            "server.subscribeConfig" => json!({"_tag":"Chunk","requestId":id,"values":[
                {"version":1,"type":"snapshot","config":config}
            ]}),
            "orchestration.v2.subscribeShell" => json!({"_tag":"Chunk","requestId":id,"values":[
                {"kind":"snapshot","snapshot":{"schemaVersion":1,"snapshotSequence":1,
                    "projects":[],"threads":[],"archivedThreads":[]}},
                {"kind":"synchronized"}
            ]}),
            _ => continue,
        };
        let _ = socket.send(Message::Text(reply.to_string().into())).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn key_saves_accept_no_content_and_are_never_redirected_or_resent() {
    static LINES: Lines = Lines(Mutex::new(Vec::new()));
    let _ = log::set_logger(&LINES);
    log::set_max_level(log::LevelFilter::Trace);

    // Where a redirect would lead: it must never be reached.
    let elsewhere = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let elsewhere_address = elsewhere.local_addr().unwrap();
    let redirected = Arc::new(AtomicUsize::new(0));
    let reached = redirected.clone();
    let sink = tokio::spawn(async move {
        while elsewhere.accept().await.is_ok() {
            reached.fetch_add(1, Ordering::SeqCst);
        }
    });

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let origin = format!("http://127.0.0.1:{port}");
    let answer = Arc::new(Mutex::new(KeyAnswer::NoContent));
    let saves = Arc::new(AtomicUsize::new(0));
    let server = {
        let (answer, saves, origin) = (answer.clone(), saves.clone(), origin.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut peek = [0_u8; 512];
                let seen = stream.peek(&mut peek).await.unwrap_or(0);
                if String::from_utf8_lossy(&peek[..seen]).contains("Upgrade: websocket") {
                    tokio::spawn(serve_socket(stream));
                    continue;
                }
                let (answer, saves, origin) =
                    (*answer.lock().unwrap(), saves.clone(), origin.clone());
                tokio::spawn(async move {
                    let (method, path, _) = read_request(&mut stream).await;
                    match (method.as_str(), path.split('?').next().unwrap_or_default()) {
                        ("GET", "/.well-known/t3/environment") => write_json(&mut stream, json!({
                            "environmentId":"native-env","label":"Native",
                            "platform":{"os":"linux","arch":"x64"},"serverVersion":"1.0.0",
                            "capabilities":{"terminal":true,"desktopIntegration":false},
                            "orchestrationProtocolVersion":
                                t3_contracts::environment::ORCHESTRATION_PROTOCOL_VERSION,
                            "httpBaseUrl":origin,"wsBaseUrl":origin.replacen("http","ws",1)
                        })).await,
                        ("POST", "/oauth/token") => write_json(&mut stream, json!({
                            "access_token":TOKEN,
                            "issued_token_type":"urn:ietf:params:oauth:token-type:access_token",
                            "token_type":"Bearer","expires_in":3600,
                            "scope":"orchestration:read orchestration:operate settings:write"
                        })).await,
                        ("GET", "/api/auth/session") => write_json(&mut stream, json!({
                            "authenticated":true,
                            "auth":{"policy":"remote-reachable","bootstrapMethods":[],
                                "sessionMethods":[],"sessionCookieName":"session"},
                            "permissions":["orchestration:read","orchestration:operate","settings:write"]
                        })).await,
                        ("POST", "/api/auth/websocket-ticket" | "/api/auth/websocket-ticket/rpc") => {
                            write_json(&mut stream, json!({
                                "ticket":"ticket","expiresAt":"2036-01-01T00:00:00.000Z"
                            })).await;
                        }
                        ("POST", "/api/voice/cloud/openai/key") => {
                            saves.fetch_add(1, Ordering::SeqCst);
                            match answer {
                                KeyAnswer::NoContent => stream
                                    .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                                    .await
                                    .unwrap(),
                                KeyAnswer::JsonNull => write_json(&mut stream, Value::Null).await,
                                KeyAnswer::Redirect => stream
                                    .write_all(format!(
                                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{elsewhere_address}/key\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    ).as_bytes())
                                    .await
                                    .unwrap(),
                                KeyAnswer::Drop => drop(stream),
                            }
                        }
                        _ => {
                            let _ = stream
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
                                .await;
                        }
                    }
                });
            }
        })
    };

    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let dir = tempfile::tempdir().unwrap();
            let secrets = Arc::new(EphemeralSecretStore::default());
            let mut config = NativeConfig::new(dir.path(), Box::new(SharedSecrets(secrets)));
            config.timeouts = Timeouts {
                connect: Duration::from_secs(5),
                http: Duration::from_secs(2),
                close: Duration::from_millis(200),
            };
            let platform = NativePlatform::open(config).await.unwrap();
            let spawner: Spawner = Rc::new(|future| {
                tokio::task::spawn_local(future);
            });
            let runtime = ClientRuntime::new(
                platform,
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawner,
            );
            runtime
                .pair(PairingInput {
                    pairing_url: Some(format!("{origin}/pair#token=t")),
                    ..Default::default()
                })
                .await
                .expect("pair with the loopback environment");
            let env = EnvironmentId::from("native-env".to_owned());
            let voice = runtime.voice_settings();
            voice.load_consent().await.unwrap();
            let mut binding = None;
            for _ in 0..200 {
                if let Ok(bound) = voice.bind(&env) {
                    binding = Some(bound);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let binding = binding.expect("the environment connects");
            let cloud = fixed_cloud_destination(env.clone(), Fixed::Openai);
            let save = |enable: bool| {
                voice.set_cloud_key(
                    &binding,
                    CloudSpeechProvider::Openai,
                    Some(SettingsSecretValue::Literal(KEY.into())),
                    enable.then(|| cloud.clone()),
                )
            };

            // `setCloudKey` answers `HttpApiSchema.NoContent`: saved, and the choice applies.
            save(true).await.expect("a 204 is a saved key");
            assert_eq!(saves.swap(0, Ordering::SeqCst), 1);
            assert_eq!(
                voice.consent().grant().map(|grant| &grant.destination),
                Some(&cloud)
            );

            // TS rejects any status but the declared one, even a `200`.
            *answer.lock().unwrap() = KeyAnswer::JsonNull;
            assert!(matches!(
                save(false).await,
                Err(ClientError::DeliveryUnknown)
            ));
            assert_eq!(saves.swap(0, Ordering::SeqCst), 1, "sent once");

            *answer.lock().unwrap() = KeyAnswer::Redirect;
            assert!(save(false).await.is_err(), "a redirect is refused");
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(saves.swap(0, Ordering::SeqCst), 1, "sent once");
            assert_eq!(redirected.load(Ordering::SeqCst), 0, "never followed");

            *answer.lock().unwrap() = KeyAnswer::Drop;
            assert!(matches!(
                save(false).await,
                Err(ClientError::DeliveryUnknown)
            ));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                saves.load(Ordering::SeqCst),
                1,
                "a lost answer is never resent"
            );
        })
        .await;

    let lines = LINES.0.lock().unwrap();
    assert!(!lines.is_empty(), "the host logged its requests");
    assert!(
        lines
            .iter()
            .all(|line| !line.contains(KEY) && !line.contains(TOKEN)),
        "no key or token in the logs"
    );
    server.abort();
    sink.abort();
}
