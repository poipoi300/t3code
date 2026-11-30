#![cfg(feature = "local-services")]
#![allow(clippy::unwrap_used)]

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use t3_contracts::server::ServerSelfUpdateOutcome;
use t3_host::self_update::{RuntimeRequest, UpdateHost, UpdateResult, update_error};
use t3_rpc::{CallEvent, CallKind, Client, Exit, Frame};
use t3_server::{
    adapters::config::{ConfigInputs, ServerFlags},
    runtime::{RunningServer, StartOptions},
};
use tokio::sync::Notify;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

const UPDATE: &str = "server.updateServer";
const PROGRESS: &str = "server.updateServerWithProgress";

#[derive(Default)]
struct Host {
    installs: AtomicUsize,
    handoffs: AtomicUsize,
    install: Notify,
    acknowledge: Notify,
    fail_install: bool,
    outcome: Option<ServerSelfUpdateOutcome>,
}

#[async_trait::async_trait]
impl UpdateHost for Host {
    fn launcher_protocol(&self) -> Option<u32> {
        Some(4)
    }
    fn startup_outcome(&self) -> Option<ServerSelfUpdateOutcome> {
        self.outcome.clone()
    }
    async fn migration_head(&self) -> Option<i64> {
        Some(91)
    }
    async fn install_runtime(&self, request: RuntimeRequest) -> UpdateResult<PathBuf> {
        assert_eq!(request.launcher_protocol, 4);
        assert_eq!(request.target_version, "0.2.0");
        self.installs.fetch_add(1, Ordering::SeqCst);
        self.install.notified().await;
        if self.fail_install {
            return Err(update_error(
                "Could not verify the t3 release archive checksum.",
            ));
        }
        Ok(PathBuf::from("fake-staged-runtime"))
    }
    async fn request_update(&self, version: &str, database: &Path) -> UpdateResult<String> {
        assert_eq!(version, "0.2.0");
        assert!(database.ends_with("userdata/statev2.sqlite"));
        self.acknowledge.notified().await;
        Ok("update-1".into())
    }
    async fn handoff_accepted(&self) {
        self.handoffs.fetch_add(1, Ordering::SeqCst);
    }
}

async fn start(root: &Path, host: Option<Arc<Host>>, updates: Value) -> RunningServer {
    let policy = root.join("policy.json");
    std::fs::write(
        &policy,
        json!({
            "schemaVersion": 1,
            "organization": "Acme",
            "limits": {"updates": updates}
        })
        .to_string(),
    )
    .unwrap();
    t3_server::runtime::start_with(
        ConfigInputs {
            flags: ServerFlags {
                base_dir: Some(root.to_string_lossy().into_owned()),
                host: Some("127.0.0.1".into()),
                port: Some(0),
                ..Default::default()
            },
            env: [(
                "T3CODE_DEV_MANAGED_POLICY_PATH".into(),
                policy.to_string_lossy().into_owned(),
            )]
            .into(),
            home: root.into(),
            process_cwd: root.into(),
            bootstrap: None,
            headless: true,
            force_auto_bootstrap: Some(false),
            service_managed: false,
            cli_log_level: None,
            automatic_port: None,
            persisted_observability: Default::default(),
            static_dir: None,
        },
        StartOptions {
            server_update_host: host.map(|host| host as Arc<dyn UpdateHost>),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

struct Rpc {
    socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    peer: Client,
}

impl Rpc {
    async fn connect(server: &RunningServer) -> Self {
        let auth = reqwest::Client::new()
            .post(format!(
                "http://{}/api/auth/browser-session",
                server.address
            ))
            .json(&json!({"credential": server.pairing_credential}))
            .send()
            .await
            .unwrap();
        let cookie = auth.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        let ticket: Value = reqwest::Client::new()
            .post(format!(
                "http://{}/api/auth/websocket-ticket/rpc",
                server.address
            ))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let (socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{}/ws?orchestrationProtocol=2&wsTicket={}",
            server.address,
            ticket["ticket"].as_str().unwrap()
        ))
        .await
        .unwrap();
        Self {
            socket,
            peer: Client::new(0, Default::default()),
        }
    }
    async fn event(&mut self) -> CallEvent {
        loop {
            while let Some(message) = self.peer.pop_outgoing() {
                let Frame::Text(frame) = t3_rpc::codec::encode(&message).unwrap() else {
                    panic!("expected a text frame");
                };
                self.socket.send(Message::Text(frame.into())).await.unwrap();
            }
            if let Some(event) = self.peer.pop_event() {
                return event;
            }
            let frame = match self.socket.next().await.unwrap().unwrap() {
                Message::Text(frame) => Frame::Text(frame.to_string()),
                Message::Binary(frame) => Frame::Binary(frame.to_vec()),
                Message::Ping(payload) => {
                    self.socket.send(Message::Pong(payload)).await.unwrap();
                    continue;
                }
                message => panic!("unexpected {message:?}"),
            };
            for message in t3_rpc::codec::decode(&frame).unwrap() {
                self.peer.receive(message, 0);
            }
        }
    }
    fn start(&mut self, method: &str, input: Value, kind: CallKind) {
        self.peer.start(method, input, kind).unwrap();
    }
    async fn exit(&mut self) -> Exit {
        let CallEvent::Exit { exit, .. } = self.event().await else {
            panic!("expected RPC exit");
        };
        exit
    }
    async fn chunk(&mut self) -> Vec<Value> {
        let CallEvent::Chunk { id, values } = self.event().await else {
            panic!("expected RPC chunk");
        };
        self.peer.acknowledge(id);
        values
    }
}

#[tokio::test]
async fn managed_update_policy_and_launcher_capability_are_enforced_at_the_socket() {
    for (host, config, target, reason) in [
        (false, json!({"mode":"auto"}), "0.2.0", None),
        (
            true,
            json!({"mode":"off"}),
            "0.2.0",
            Some("Acme manages T3 Code updates."),
        ),
        (
            true,
            json!({"mode":"auto","allowNightly":false}),
            "0.2.0-nightly.20261130.1",
            Some("Acme manages T3 Code updates. Only stable releases can be installed."),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let fake = Arc::new(Host::default());
        let server = start(root.path(), host.then(|| fake.clone()), config.clone()).await;
        let mut rpc = Rpc::connect(&server).await;
        rpc.start("server.getConfig", json!({}), CallKind::Unary);
        let Exit::Success { value: Some(value) } = rpc.exit().await else {
            panic!("expected server config")
        };
        assert_eq!(
            value["managedPolicy"]["limits"]["updates"]["mode"],
            config["mode"]
        );
        assert_eq!(
            value["environment"]["capabilities"]["serverSelfUpdateProgress"],
            if host { json!(true) } else { Value::Null }
        );
        for (method, kind) in [(UPDATE, CallKind::Unary), (PROGRESS, CallKind::Stream)] {
            assert_eq!(server.unserved_methods.contains(&method), !host);
            if let Some(reason) = reason {
                rpc.start(method, json!({"targetVersion":target}), kind);
                let encoded = serde_json::to_value(rpc.exit().await).unwrap();
                assert!(encoded.to_string().contains(reason), "{encoded}");
            }
        }
        assert_eq!(fake.installs.load(Ordering::SeqCst), 0);
        drop(rpc);
        server.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn managed_update_stream_reports_stages_and_correlates_the_launcher_handoff() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(Host::default());
    let server = start(root.path(), Some(fake.clone()), json!({"mode":"auto"})).await;
    let mut rpc = Rpc::connect(&server).await;
    rpc.start(
        PROGRESS,
        json!({"targetVersion": "0.2.0"}),
        CallKind::Stream,
    );
    assert_eq!(
        rpc.chunk().await,
        [json!({"type":"progress","stage":"downloading"})]
    );
    fake.install.notify_one();
    assert_eq!(
        rpc.chunk().await,
        [json!({"type":"progress","stage":"installing"})]
    );
    assert_eq!(fake.handoffs.load(Ordering::SeqCst), 0);
    fake.acknowledge.notify_one();
    assert_eq!(
        rpc.chunk().await,
        [
            json!({"type":"complete","result":{"targetVersion":"0.2.0","method":"boot-service","updateId":"update-1"}})
        ]
    );
    assert!(matches!(rpc.exit().await, Exit::Success { .. }));
    assert_eq!(fake.installs.load(Ordering::SeqCst), 1);
    assert_eq!(fake.handoffs.load(Ordering::SeqCst), 1);
    drop(rpc);
    server.shutdown().await.unwrap();

    let outcome = json!({
        "id":"update-1",
        "status":"rolled-back",
        "fromVersion":"0.1.0",
        "targetVersion":"0.2.0",
        "reason":"Trial failed",
    });
    let restarted = start(
        root.path(),
        Some(Arc::new(Host {
            outcome: Some(serde_json::from_value(outcome.clone()).unwrap()),
            ..Host::default()
        })),
        json!({"mode":"auto"}),
    )
    .await;
    let mut rpc = Rpc::connect(&restarted).await;
    rpc.start("subscribeServerLifecycle", json!({}), CallKind::Stream);
    loop {
        if let Some(ready) = rpc
            .chunk()
            .await
            .into_iter()
            .find(|event| event["type"] == "ready")
        {
            assert_eq!(ready["payload"]["updateOutcome"], outcome);
            break;
        }
    }
    drop(rpc);
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_install_reports_its_reason_without_asking_the_launcher_to_restart() {
    let root = tempfile::tempdir().unwrap();
    let fake = Arc::new(Host {
        fail_install: true,
        ..Host::default()
    });
    let server = start(root.path(), Some(fake.clone()), json!({"mode":"auto"})).await;
    let mut rpc = Rpc::connect(&server).await;
    rpc.start(PROGRESS, json!({"targetVersion":"0.2.0"}), CallKind::Stream);
    assert_eq!(
        rpc.chunk().await,
        [json!({"type":"progress","stage":"downloading"})]
    );
    fake.install.notify_one();
    let exit = serde_json::to_value(rpc.exit().await).unwrap();
    assert!(
        exit.to_string()
            .contains("Could not verify the t3 release archive checksum."),
        "{exit}"
    );
    assert_eq!(fake.installs.load(Ordering::SeqCst), 1);
    assert_eq!(fake.handoffs.load(Ordering::SeqCst), 0);
    drop(rpc);
    server.shutdown().await.unwrap();
}
