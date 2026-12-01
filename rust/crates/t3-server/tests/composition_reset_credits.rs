#![cfg(feature = "providers")]
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)]

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
    },
};
use t3_provider::{
    codex_installation::*,
    discovery::{Driver, VersionProbe},
    native_probe::*,
    native_provider::ExecutableProbe,
    sensitive::*,
    transport::*,
};
use t3_rpc::{CallEvent, CallKind, Client, Exit, Frame};
use t3_server::adapters::config::{ConfigInputs, ServerFlags};
use tokio::sync::Notify;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

const CLAUDE_CANARY_A: &str = "sk-ant-oat01-canary-alpha-918273";
const CLAUDE_CANARY_B: &str = "sk-ant-oat01-canary-beta-645342";
const HUB_CANARY_KEY: &str = "hub-canary-management-key-556677";

struct RpcSession {
    socket: Socket,
    client: Client,
    chunks: std::collections::VecDeque<Value>,
}

impl RpcSession {
    async fn connect(address: std::net::SocketAddr, cookie: &str) -> Self {
        let http = reqwest::Client::new();
        let ticket: Value = http
            .post(format!("http://{address}/api/auth/websocket-ticket/rpc"))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let (socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{address}/ws?orchestrationProtocol=2&wsTicket={}",
            ticket["ticket"].as_str().unwrap()
        ))
        .await
        .unwrap();
        Self {
            socket,
            client: Client::new(0, Default::default()),
            chunks: Default::default(),
        }
    }

    async fn flush(&mut self) {
        while let Some(message) = self.client.pop_outgoing() {
            let Frame::Text(text) = t3_rpc::codec::encode(&message).unwrap() else {
                panic!("text frame expected");
            };
            self.socket.send(Message::Text(text.into())).await.unwrap();
        }
    }

    async fn event(&mut self) -> CallEvent {
        loop {
            self.flush().await;
            if let Some(event) = self.client.pop_event() {
                return event;
            }
            let frame = match self.socket.next().await.unwrap().unwrap() {
                Message::Text(text) => Frame::Text(text.to_string()),
                Message::Binary(bytes) => Frame::Binary(bytes.to_vec()),
                Message::Ping(payload) => {
                    self.socket.send(Message::Pong(payload)).await.unwrap();
                    continue;
                }
                other => panic!("connection ended: {other:?}"),
            };
            for message in t3_rpc::codec::decode(&frame).unwrap() {
                self.client.receive(message, 0);
            }
        }
    }

    async fn call(&mut self, tag: &str, payload: Value) -> Exit {
        let id = self.client.start(tag, payload, CallKind::Unary).unwrap();
        loop {
            match self.event().await {
                CallEvent::Exit { id: done, exit } if done == id => return exit,
                CallEvent::Chunk { id, values } => {
                    self.client.acknowledge(id);
                    self.chunks.extend(values);
                }
                _ => {}
            }
        }
    }

    fn subscribe(&mut self, tag: &str, payload: Value) {
        self.client.start(tag, payload, CallKind::Stream).unwrap();
    }

    async fn chunk(&mut self) -> Value {
        if let Some(value) = self.chunks.pop_front() {
            return value;
        }
        match self.event().await {
            CallEvent::Chunk { id, values } => {
                self.client.acknowledge(id);
                values.into_iter().next().unwrap()
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

struct TestServer {
    _temp: tempfile::TempDir,
    effects: Arc<MockEffects>,
    runtime: t3_server::runtime::RunningServer,
    origin: String,
    admin_cookie: String,
}

impl TestServer {
    async fn start() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        std::fs::create_dir_all(home.join("userdata")).unwrap();

        let claude_a_dir = home.join("claude-a-cfg");
        let claude_b_dir = home.join("claude-b-cfg");
        std::fs::create_dir_all(&claude_a_dir).unwrap();
        std::fs::create_dir_all(&claude_b_dir).unwrap();
        std::fs::write(
            claude_a_dir.join(".credentials.json"),
            json!({"claudeAiOauth":{"accessToken": CLAUDE_CANARY_A}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            claude_a_dir.join(".claude.json"),
            json!({"oauthAccount":{"organizationUuid":"org-a"}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            claude_b_dir.join(".credentials.json"),
            json!({"claudeAiOauth":{"accessToken": CLAUDE_CANARY_B}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            claude_b_dir.join(".claude.json"),
            json!({"oauthAccount":{"organizationUuid":"org-b"}}).to_string(),
        )
        .unwrap();

        std::fs::write(
            home.join("userdata/settings.json"),
            json!({
                "enableProviderUpdateChecks": false,
                "providerInstances": {
                    "claude-a": {
                        "driver": "claudeAgent",
                        "enabled": true,
                        "environment": [{"name": "CLAUDE_CONFIG_DIR", "value": claude_a_dir}],
                        "config": {"binaryPath": "fixture-claude-a"}
                    },
                    "claude-b": {
                        "driver": "claudeAgent",
                        "enabled": true,
                        "environment": [{"name": "CLAUDE_CONFIG_DIR", "value": claude_b_dir}],
                        "config": {"binaryPath": "fixture-claude-b"}
                    }
                },
                "usageLimitSources": {
                    "fixture-hub": {
                        "kind": "cliproxy",
                        "url": "http://127.0.0.1:8317",
                        "managementKey": HUB_CANARY_KEY,
                        "enabled": true
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let env = ["SystemRoot", "ComSpec", "WINDIR"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_owned(), v)))
            .chain(std::iter::once((
                "T3CODE_DEV_MANAGED_POLICY_PATH".into(),
                home.join("no-policy.json").to_string_lossy().into_owned(),
            )))
            .collect();

        let effects = Arc::new(MockEffects::default());
        let runtime = t3_server::runtime::start_with(
            ConfigInputs {
                flags: ServerFlags {
                    base_dir: Some(home.to_string_lossy().into_owned()),
                    host: Some("127.0.0.1".into()),
                    port: Some(0),
                    ..Default::default()
                },
                env,
                home: home.into(),
                process_cwd: home.into(),
                bootstrap: None,
                headless: true,
                force_auto_bootstrap: Some(false),
                service_managed: false,
                cli_log_level: None,
                automatic_port: None,
                persisted_observability: Default::default(),
                static_dir: None,
            },
            t3_server::runtime::StartOptions {
                provider_effects: Some(effects_for(effects.clone())),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let origin = format!("http://{}", runtime.address);
        let http = reqwest::Client::new();
        let paired = http
            .post(format!("{origin}/api/auth/browser-session"))
            .json(&json!({"credential": runtime.pairing_credential}))
            .send()
            .await
            .unwrap();
        let admin_cookie = paired.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();

        Self {
            _temp: temp,
            effects,
            runtime,
            origin,
            admin_cookie,
        }
    }

    async fn admin_session(&self) -> RpcSession {
        RpcSession::connect(self.runtime.address, &self.admin_cookie).await
    }

    async fn scoped_session(&self, scopes: &[&str]) -> RpcSession {
        let http = reqwest::Client::new();
        let grant: Value = http
            .post(format!("{}/api/auth/pairing-token", self.origin))
            .header("cookie", &self.admin_cookie)
            .json(&json!({ "scopes": scopes }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let paired = http
            .post(format!("{}/api/auth/browser-session", self.origin))
            .json(&json!({"credential": grant["credential"]}))
            .send()
            .await
            .unwrap();
        let cookie = paired.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        RpcSession::connect(self.runtime.address, &cookie).await
    }
}

fn ok(exit: Exit) -> Value {
    match exit {
        Exit::Success { value } => value.unwrap_or(Value::Null),
        other => panic!(
            "expected success, got {}",
            serde_json::to_value(other).unwrap()
        ),
    }
}

fn failure_value(exit: Exit) -> Value {
    let encoded = serde_json::to_value(&exit).unwrap();
    let cause = &encoded["cause"][0];
    let value = if cause["error"].is_null() {
        &cause["defect"]
    } else {
        &cause["error"]
    };
    assert!(!value.is_null(), "expected a failure, got {encoded}");
    value.clone()
}

struct MockEffects {
    now: AtomicI64,
    claude_a_redeemed: AtomicBool,
    hub_a_redeemed: AtomicBool,
    claude_rate_limited: AtomicBool,
    claude_posts: AtomicUsize,
    hub_redeem_posts: AtomicUsize,
    hub_reset_quota_posts: AtomicUsize,
    gate_claude_post: AtomicBool,
    claude_post_started: Notify,
    claude_post_release: Notify,
    gate_hub_post: AtomicBool,
    hub_post_started: Notify,
    hub_post_release: Notify,
    urls: Mutex<Vec<String>>,
}

impl Default for MockEffects {
    fn default() -> Self {
        Self {
            now: AtomicI64::new(1_800_000_000_000),
            claude_a_redeemed: AtomicBool::new(false),
            hub_a_redeemed: AtomicBool::new(false),
            claude_rate_limited: AtomicBool::new(false),
            claude_posts: AtomicUsize::new(0),
            hub_redeem_posts: AtomicUsize::new(0),
            hub_reset_quota_posts: AtomicUsize::new(0),
            gate_claude_post: AtomicBool::new(false),
            claude_post_started: Notify::new(),
            claude_post_release: Notify::new(),
            gate_hub_post: AtomicBool::new(false),
            hub_post_started: Notify::new(),
            hub_post_release: Notify::new(),
            urls: Mutex::new(Vec::new()),
        }
    }
}

impl ProviderClock for MockEffects {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl HttpTransport for MockEffects {
    async fn send(&self, request: HttpRequest) -> ServiceResult<HttpResponse> {
        let raw = self.raw(request).await?;
        let body: Value =
            serde_json::from_slice(raw.body.expose()).map_err(|_| ServiceError::Response)?;
        Ok(HttpResponse {
            status: raw.status,
            body: Sensitive::new(body),
        })
    }

    async fn raw(&self, request: HttpRequest) -> ServiceResult<RawHttpResponse> {
        let debug = format!("{request:?}");
        assert!(!debug.contains(CLAUDE_CANARY_A));
        assert!(!debug.contains(CLAUDE_CANARY_B));
        assert!(!debug.contains(HUB_CANARY_KEY));
        self.urls.lock().unwrap().push(request.url.clone());

        let (status, body) = match request.url.as_str() {
            "https://api.anthropic.com/api/oauth/usage" => {
                let auth = request.headers["authorization"].expose().as_str();
                if auth == format!("Bearer {CLAUDE_CANARY_A}") {
                    let used = if self.claude_a_redeemed.load(Ordering::SeqCst) {
                        0
                    } else {
                        100
                    };
                    (
                        200,
                        json!({
                            "five_hour": {"utilization": used, "resets_at": "2028-01-01T05:00:00.000Z"},
                            "seven_day": {"utilization": used, "resets_at": "2028-01-07T00:00:00.000Z"}
                        }),
                    )
                } else {
                    (
                        200,
                        json!({
                            "five_hour": {"utilization": 85, "resets_at": "2028-01-01T05:00:00.000Z"}
                        }),
                    )
                }
            }
            "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1" => {
                let auth = request.headers["authorization"].expose().as_str();
                if auth == format!("Bearer {CLAUDE_CANARY_A}") {
                    if self.claude_a_redeemed.load(Ordering::SeqCst) {
                        (
                            200,
                            json!({"cedar_ember":{"eligible":true,"next_grant_id":null,"grants":[]}}),
                        )
                    } else {
                        (
                            200,
                            json!({"cedar_ember":{
                                "eligible":true,
                                "next_grant_id":"grant-a",
                                "grants":[{"id":"grant-a","resets_left":1,"usable_now":true,"clears":["five_hour"]}]
                            }}),
                        )
                    }
                } else {
                    (
                        200,
                        json!({"cedar_ember":{
                            "eligible":true,
                            "next_grant_id":"grant-b",
                            "grants":[{"id":"grant-b","resets_left":1,"usable_now":true,"clears":["five_hour"]}]
                        }}),
                    )
                }
            }
            "https://api.anthropic.com/api/organizations/org-a/reset_rate_limits" => {
                assert_eq!(
                    request.headers["authorization"].expose().as_str(),
                    format!("Bearer {CLAUDE_CANARY_A}")
                );
                self.claude_posts.fetch_add(1, Ordering::SeqCst);
                if self.gate_claude_post.load(Ordering::SeqCst) {
                    self.claude_post_started.notify_one();
                    self.claude_post_release.notified().await;
                }
                if self.claude_rate_limited.load(Ordering::SeqCst) {
                    (
                        429,
                        json!({"error": format!("rate limited {CLAUDE_CANARY_A}")}),
                    )
                } else {
                    self.claude_a_redeemed.store(true, Ordering::SeqCst);
                    self.now.fetch_add(1_000, Ordering::SeqCst);
                    (200, json!({"result": "reset"}))
                }
            }
            "http://127.0.0.1:8317/v0/management/auth-files" => {
                assert_eq!(
                    request.headers["authorization"].expose().as_str(),
                    format!("Bearer {HUB_CANARY_KEY}")
                );
                (
                    200,
                    json!({
                        "files": [
                            {
                                "id": "acct-a.json",
                                "auth_index": "idx-a",
                                "provider": "codex",
                                "email": "alpha@example.invalid",
                                "id_token": {"chatgpt_account_id": "ws-a", "plan_type": "plus"}
                            },
                            {
                                "id": "acct-b.json",
                                "auth_index": "idx-b",
                                "provider": "codex",
                                "email": "beta@example.invalid",
                                "id_token": {"chatgpt_account_id": "ws-b", "plan_type": "plus"}
                            }
                        ]
                    }),
                )
            }
            "http://127.0.0.1:8317/v0/management/api-call" => {
                assert_eq!(
                    request.headers["authorization"].expose().as_str(),
                    format!("Bearer {HUB_CANARY_KEY}")
                );
                let payload: Value =
                    serde_json::from_str(request.body.as_ref().unwrap().expose()).unwrap();
                let url = payload["url"].as_str().unwrap_or("");
                let idx = payload["auth_index"].as_str().unwrap_or("");
                if url.contains("/wham/rate-limit-reset-credits/consume") {
                    self.hub_redeem_posts.fetch_add(1, Ordering::SeqCst);
                    if self.gate_hub_post.load(Ordering::SeqCst) {
                        self.hub_post_started.notify_one();
                        self.hub_post_release.notified().await;
                    }
                    self.hub_a_redeemed.store(true, Ordering::SeqCst);
                    (
                        200,
                        json!({"status_code": 200, "body": json!({"code": "reset"}).to_string()}),
                    )
                } else if url.contains("/wham/rate-limit-reset-credits") {
                    let credits = if idx == "idx-a" {
                        if self.hub_a_redeemed.load(Ordering::SeqCst) {
                            json!([])
                        } else {
                            json!([{
                                "id": "credit-a",
                                "expires_at": "2099-01-01T00:00:00.000Z",
                                "status": "available",
                                "reset_type": "codex_rate_limits"
                            }])
                        }
                    } else {
                        json!([{
                            "id": "credit-b",
                            "expires_at": "2099-01-01T00:00:00.000Z",
                            "status": "available",
                            "reset_type": "codex_rate_limits"
                        }])
                    };
                    (
                        200,
                        json!({"status_code": 200, "body": json!({"credits": credits}).to_string()}),
                    )
                } else {
                    let used = if idx == "idx-a" && self.hub_a_redeemed.load(Ordering::SeqCst) {
                        0
                    } else {
                        100
                    };
                    (
                        200,
                        json!({
                            "status_code": 200,
                            "body": json!({"rate_limit": {"primary_window": {"used_percent": used}}}).to_string()
                        }),
                    )
                }
            }
            "http://127.0.0.1:8317/v0/management/reset-quota" => {
                assert_eq!(
                    request.headers["authorization"].expose().as_str(),
                    format!("Bearer {HUB_CANARY_KEY}")
                );
                self.hub_reset_quota_posts.fetch_add(1, Ordering::SeqCst);
                (200, json!({"ok": true}))
            }
            other => panic!("unexpected outbound URL in loopback-only test: {other}"),
        };

        Ok(RawHttpResponse {
            status,
            content_type: Some("application/json".into()),
            body: Sensitive::new(serde_json::to_vec(&body).unwrap()),
        })
    }
}

#[async_trait]
impl NativeProbe for MockEffects {
    async fn codex(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
        Err(ServiceError::Unavailable)
    }

    async fn claude(&self, launch: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
        let is_a = launch.executable.contains("claude-a");
        let used = if is_a && self.claude_a_redeemed.load(Ordering::SeqCst) {
            0
        } else {
            100
        };
        Ok(Sensitive::new(json!({
            "initialize": {
                "models": [],
                "commands": [],
                "account": {
                    "email": if is_a { "alpha@example.invalid" } else { "beta@example.invalid" },
                    "organizationUuid": if is_a { "org-a" } else { "org-b" },
                    "subscriptionType": "max"
                }
            },
            "workspaceId": if is_a { "org-a" } else { "org-b" },
            "usage": {
                "rate_limits_available": true,
                "rate_limits": {
                    "five_hour": {"utilization": used, "resets_at": "2028-01-01T05:00:00.000Z"},
                    "seven_day": {"utilization": used, "resets_at": "2028-01-07T00:00:00.000Z"}
                }
            }
        })))
    }
}

#[async_trait]
impl ExecutableProbe for MockEffects {
    async fn version(
        &self,
        driver: Driver,
        binary: &str,
        _: &t3_provider::environment::Environment,
        _: &Path,
    ) -> ServiceResult<VersionProbe> {
        if driver == Driver::Claude && binary.starts_with("fixture-claude") {
            return Ok(VersionProbe {
                installed: true,
                version: Some("2.1.301".into()),
                status: t3_contracts::server::ServerProviderState::Ready,
                message: None,
                resolved_executable: Some(binary.into()),
            });
        }
        Ok(VersionProbe {
            installed: false,
            version: None,
            status: t3_contracts::server::ServerProviderState::Error,
            message: Some("not installed".into()),
            resolved_executable: None,
        })
    }
}

#[async_trait]
impl ReleaseTransport for MockEffects {
    async fn latest(&self, _: &str) -> ServiceResult<Option<ReleaseAsset>> {
        Ok(None)
    }
    async fn download(
        &self,
        _: &ReleaseAsset,
        _: &Path,
        _: tokio::sync::watch::Sender<u64>,
    ) -> ServiceResult<()> {
        std::future::pending().await
    }
}

#[async_trait]
impl CodexExecutableValidator for MockEffects {
    async fn validate(
        &self,
        _: &Path,
        _: &str,
        _: &t3_provider::environment::Environment,
    ) -> ServiceResult<()> {
        Err(ServiceError::Response)
    }
}

fn effects_for(effects: Arc<MockEffects>) -> Arc<t3_server::adapters::providers::ProviderEffects> {
    Arc::new(t3_server::adapters::providers::ProviderEffects {
        http: effects.clone(),
        clock: effects.clone(),
        protocols: effects.clone(),
        executables: effects.clone(),
        codex: t3_provider::domain::CodexInstallEffects {
            transport: effects.clone(),
            validator: effects.clone(),
            local: Arc::new(NoLocalCodex),
        },
        maintenance_probe: None,
        maintenance_executor: None,
        registry_fetch: None,
        registry_commands: None,
        registry_downloads: None,
    })
}

#[tokio::test]
async fn claude_instance_redemption_publishes_refreshed_snapshot_and_blocks_cross_instance_credit()
{
    let server = TestServer::start().await;
    let mut admin = server.admin_session().await;

    admin.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
    let _snapshot = admin.chunk().await;
    let _sources = admin.chunk().await;

    let refreshed = ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);
    let providers = refreshed["providers"].as_array().unwrap();
    let claude_a = providers
        .iter()
        .find(|p| p["instanceId"] == "claude-a")
        .unwrap();
    assert_eq!(claude_a["usageLimits"]["resetCredits"]["availableCount"], 1);

    // Cross-instance credit id ("grant-b" belongs to claude-b) is refused with zero upstream POSTs.
    let cross = ok(admin
        .call(
            "provider.consumeResetCredit",
            json!({"instanceId": "claude-a", "creditId": "grant-b"}),
        )
        .await);
    assert_eq!(cross["outcome"], "noCredit");
    assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);

    // Valid redemption on claude-a spends one credit and publishes refreshed limits on the stream.
    let result = ok(admin
        .call(
            "provider.consumeResetCredit",
            json!({"instanceId": "claude-a", "creditId": "grant-a"}),
        )
        .await);
    assert_eq!(result["outcome"], "reset");
    assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);

    let mut saw_cleared = false;
    for _ in 0..8 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), admin.chunk())
            .await
            .unwrap();
        if event["type"] == "providerStatuses"
            && let Some(a) = event["payload"]["providers"]
                .as_array()
                .and_then(|ps| ps.iter().find(|p| p["instanceId"] == "claude-a"))
            && a["usageLimits"]["windows"][0]["usedPercent"] == 0
        {
            saw_cleared = true;
            break;
        }
    }
    assert!(
        saw_cleared,
        "expected providerStatuses stream update with cleared usage limits"
    );

    drop(admin);
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn hub_source_redemption_clears_cooldown_publishes_snapshot_and_blocks_cross_account() {
    let server = TestServer::start().await;
    let mut admin = server.admin_session().await;

    admin.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
    let _snapshot = admin.chunk().await;
    let _sources = admin.chunk().await;

    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    // Cross-account redemption: credit-b belongs to acct-b.json, not acct-a.json.
    let cross = failure_value(
        admin
            .call(
                "provider.consumeResetCredit",
                json!({
                    "sourceId": "fixture-hub",
                    "accountId": "acct-a.json",
                    "creditId": "credit-b"
                }),
            )
            .await,
    );
    assert_eq!(cross["_tag"], "UsageLimitSourceError");
    assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 0);

    // Valid hub redemption succeeds, clears hub cooldown, and publishes usageLimitSourcesUpdated.
    let result = ok(admin
        .call(
            "provider.consumeResetCredit",
            json!({
                "sourceId": "fixture-hub",
                "accountId": "acct-a.json",
                "creditId": "credit-a"
            }),
        )
        .await);
    assert_eq!(result["outcome"], "reset");
    assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.effects.hub_reset_quota_posts.load(Ordering::SeqCst),
        1
    );

    let mut saw_hub_update = false;
    for _ in 0..8 {
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), admin.chunk())
            .await
            .unwrap();
        if event["type"] == "usageLimitSourcesUpdated"
            && let Some(source) = event["payload"]["sources"]
                .as_array()
                .and_then(|ss| ss.iter().find(|s| s["id"] == "fixture-hub"))
            && let Some(acct_a) = source["accounts"]
                .as_array()
                .and_then(|aa| aa.iter().find(|a| a["id"] == "acct-a.json"))
            && acct_a["usageLimits"]["windows"][0]["usedPercent"] == 0
        {
            saw_hub_update = true;
            break;
        }
    }
    assert!(
        saw_hub_update,
        "expected usageLimitSourcesUpdated stream event with cleared hub limits"
    );

    drop(admin);
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn guests_and_sessions_without_providers_manage_are_refused_server_side() {
    let server = TestServer::start().await;
    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    // Operator session without providers:manage is refused for both instance and source inputs.
    let mut no_manage = server
        .scoped_session(&[
            "orchestration:read",
            "orchestration:operate",
            "diagnostics:read",
            "settings:write",
        ])
        .await;
    for payload in [
        json!({"instanceId": "claude-a", "creditId": "grant-a"}),
        json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"}),
    ] {
        let err = failure_value(no_manage.call("provider.consumeResetCredit", payload).await);
        assert_eq!(err["_tag"], "EnvironmentAuthorizationError");
        assert_eq!(err["requiredPermission"], "providers:manage");
    }

    // Minimal guest-like read-only session is also refused.
    let mut guest_like = server.scoped_session(&["orchestration:read"]).await;
    let err = failure_value(
        guest_like
            .call(
                "provider.consumeResetCredit",
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await,
    );
    assert_eq!(err["_tag"], "EnvironmentAuthorizationError");
    assert_eq!(err["requiredPermission"], "providers:manage");

    // Unauthenticated / guest-only cookie cannot mint an RPC WebSocket ticket at all.
    let http = reqwest::Client::new();
    let guest_ticket = http
        .post(format!("{}/api/auth/websocket-ticket/rpc", server.origin))
        .header("cookie", "t3_guest_session=guest.invalid")
        .send()
        .await
        .unwrap();
    assert_eq!(guest_ticket.status(), 401);

    assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);
    assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 0);

    drop((guest_like, no_manage, admin));
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_two_client_redemptions_spend_at_most_one_credit() {
    let server = TestServer::start().await;
    let mut client1 = server.admin_session().await;
    let mut client2 = server.admin_session().await;
    ok(client1
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    // 1. Concurrent Claude instance redemptions from two independent sockets.
    server
        .effects
        .gate_claude_post
        .store(true, Ordering::SeqCst);
    let first = tokio::spawn(async move {
        let exit = client1
            .call(
                "provider.consumeResetCredit",
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await;
        (client1, exit)
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        server.effects.claude_post_started.notified(),
    )
    .await
    .expect("first claude redeem started");
    let second = tokio::spawn(async move {
        let exit = client2
            .call(
                "provider.consumeResetCredit",
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await;
        (client2, exit)
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    server.effects.claude_post_release.notify_one();

    let (r1, r2) = tokio::join!(first, second);
    let ((mut client1, e1), (mut client2, e2)) = (r1.unwrap(), r2.unwrap());
    let mut outcomes = vec![
        ok(e1)["outcome"].as_str().unwrap().to_owned(),
        ok(e2)["outcome"].as_str().unwrap().to_owned(),
    ];
    outcomes.sort();
    assert_eq!(outcomes, vec!["alreadyRedeemed", "reset"]);
    assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);

    // 2. Concurrent hub source redemptions from two independent sockets.
    server.effects.gate_hub_post.store(true, Ordering::SeqCst);
    let first_hub = tokio::spawn(async move {
        let exit = client1
            .call(
                "provider.consumeResetCredit",
                json!({
                    "sourceId": "fixture-hub",
                    "accountId": "acct-a.json",
                    "creditId": "credit-a"
                }),
            )
            .await;
        (client1, exit)
    });
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        server.effects.hub_post_started.notified(),
    )
    .await
    .expect("first hub redeem started");
    let second_hub = tokio::spawn(async move {
        let exit = client2
            .call(
                "provider.consumeResetCredit",
                json!({
                    "sourceId": "fixture-hub",
                    "accountId": "acct-a.json",
                    "creditId": "credit-a"
                }),
            )
            .await;
        (client2, exit)
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    server.effects.hub_post_release.notify_one();

    let (rh1, rh2) = tokio::join!(first_hub, second_hub);
    let ((client1, h1), (client2, h2)) = (rh1.unwrap(), rh2.unwrap());
    let mut hub_outcomes = vec![
        ok(h1)["outcome"].as_str().unwrap().to_owned(),
        ok(h2)["outcome"].as_str().unwrap().to_owned(),
    ];
    hub_outcomes.sort();
    assert_eq!(hub_outcomes, vec!["alreadyRedeemed", "reset"]);
    assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 1);

    drop((client1, client2));
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn typed_errors_match_contract_and_never_leak_credential_canaries() {
    let server = TestServer::start().await;
    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    // Unknown instance -> ProviderSetupError.
    let unknown = failure_value(
        admin
            .call(
                "provider.consumeResetCredit",
                json!({"instanceId": "does-not-exist"}),
            )
            .await,
    );
    assert_eq!(unknown["_tag"], "ProviderSetupError");
    assert_eq!(unknown["operation"], "consume-reset-credit");

    // Missing hub source -> UsageLimitSourceError.
    let missing_source = failure_value(
        admin
            .call(
                "provider.consumeResetCredit",
                json!({
                    "sourceId": "missing-hub",
                    "accountId": "acct-a.json",
                    "creditId": "credit-a"
                }),
            )
            .await,
    );
    assert_eq!(missing_source["_tag"], "UsageLimitSourceError");

    // Hostile 429 body containing the OAuth token canary never leaks into RPC error.
    server
        .effects
        .claude_rate_limited
        .store(true, Ordering::SeqCst);
    let rate_limited = failure_value(
        admin
            .call(
                "provider.consumeResetCredit",
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await,
    );
    assert_eq!(rate_limited["_tag"], "ProviderSetupError");
    let rendered = rate_limited.to_string();
    assert!(!rendered.contains(CLAUDE_CANARY_A), "{rendered}");
    assert!(!rendered.contains(CLAUDE_CANARY_B), "{rendered}");
    assert!(!rendered.contains(HUB_CANARY_KEY), "{rendered}");

    drop(admin);
    server.runtime.shutdown().await.unwrap();
}
