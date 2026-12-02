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
        let id = self.start_call(tag, payload).await;
        self.wait_exit(id).await
    }

    async fn start_call(&mut self, tag: &str, payload: Value) -> t3_rpc::RequestId {
        let id = self.client.start(tag, payload, CallKind::Unary).unwrap();
        self.flush().await;
        id
    }

    async fn wait_exit(&mut self, id: t3_rpc::RequestId) -> Exit {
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
        Self::start_with_options(None, false).await
    }

    async fn start_with_options(managed_policy: Option<Value>, claude_a_disabled: bool) -> Self {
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
                        "enabled": !claude_a_disabled,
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

        let policy_path = home.join("managed-policy.json");
        if let Some(policy) = managed_policy {
            std::fs::write(&policy_path, policy.to_string()).unwrap();
        }
        let env = ["SystemRoot", "ComSpec", "WINDIR"]
            .into_iter()
            .filter_map(|k| std::env::var(k).ok().map(|v| (k.to_owned(), v)))
            .chain(std::iter::once((
                "T3CODE_DEV_MANAGED_POLICY_PATH".into(),
                policy_path.to_string_lossy().into_owned(),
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
    freeze_clock: AtomicBool,
    claude_a_redeemed: AtomicBool,
    keep_grant: AtomicBool,
    has_weekly_grant: AtomicBool,
    hub_a_redeemed: AtomicBool,
    claude_rate_limited: AtomicBool,
    claude_status_override: std::sync::atomic::AtomicU16,
    claude_posts: AtomicUsize,
    hub_redeem_posts: AtomicUsize,
    hub_reset_quota_posts: AtomicUsize,
    gate_claude_post: AtomicBool,
    claude_post_started: Notify,
    claude_post_release: Notify,
    gate_claude_refresh: AtomicBool,
    claude_refresh_started: Notify,
    claude_refresh_release: Notify,
    gate_hub_post: AtomicBool,
    hub_post_started: Notify,
    hub_post_release: Notify,
    hang_reset_quota: AtomicBool,
    claude_post_keys: Mutex<Vec<String>>,
    claude_post_grants: Mutex<Vec<String>>,
    urls: Mutex<Vec<String>>,
    gate_hub_refresh: AtomicBool,
    hub_refresh_started: Notify,
    hub_refresh_release: Notify,
    fail_usage_after_redeem: AtomicBool,
    slow_probe_ms: std::sync::atomic::AtomicU64,
    hub_redeem_ids: Mutex<Vec<String>>,
}

impl Default for MockEffects {
    fn default() -> Self {
        Self {
            now: AtomicI64::new(1_800_000_000_000),
            freeze_clock: AtomicBool::new(false),
            claude_a_redeemed: AtomicBool::new(false),
            keep_grant: AtomicBool::new(false),
            has_weekly_grant: AtomicBool::new(false),
            hub_a_redeemed: AtomicBool::new(false),
            claude_rate_limited: AtomicBool::new(false),
            claude_status_override: std::sync::atomic::AtomicU16::new(0),
            claude_posts: AtomicUsize::new(0),
            hub_redeem_posts: AtomicUsize::new(0),
            hub_reset_quota_posts: AtomicUsize::new(0),
            gate_claude_post: AtomicBool::new(false),
            claude_post_started: Notify::new(),
            claude_post_release: Notify::new(),
            gate_claude_refresh: AtomicBool::new(false),
            claude_refresh_started: Notify::new(),
            claude_refresh_release: Notify::new(),
            gate_hub_post: AtomicBool::new(false),
            hub_post_started: Notify::new(),
            hub_post_release: Notify::new(),
            hang_reset_quota: AtomicBool::new(false),
            claude_post_keys: Mutex::new(Vec::new()),
            claude_post_grants: Mutex::new(Vec::new()),
            urls: Mutex::new(Vec::new()),
            gate_hub_refresh: AtomicBool::new(false),
            hub_refresh_started: Notify::new(),
            hub_refresh_release: Notify::new(),
            fail_usage_after_redeem: AtomicBool::new(false),
            slow_probe_ms: std::sync::atomic::AtomicU64::new(0),
            hub_redeem_ids: Mutex::new(Vec::new()),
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
                    if self.claude_a_redeemed.load(Ordering::SeqCst)
                        && !self.keep_grant.load(Ordering::SeqCst)
                    {
                        (
                            200,
                            json!({"cedar_ember":{"eligible":true,"next_grant_id":null,"grants":[]}}),
                        )
                    } else {
                        let mut grants = vec![json!({
                            "id": "grant-a",
                            "resets_left": 1,
                            "usable_now": true,
                            "clears": ["five_hour"]
                        })];
                        if self.has_weekly_grant.load(Ordering::SeqCst) {
                            grants.push(json!({
                                "id": "grant-a-weekly",
                                "resets_left": 1,
                                "usable_now": true,
                                "clears": ["seven_day"]
                            }));
                        }
                        (
                            200,
                            json!({"cedar_ember":{
                                "eligible":true,
                                "next_grant_id":"grant-a",
                                "grants": grants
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
                if let Some(body) = &request.body
                    && let Ok(parsed) = serde_json::from_str::<Value>(body.expose())
                {
                    if let Some(key) = parsed["request_id"].as_str() {
                        self.claude_post_keys.lock().unwrap().push(key.to_owned());
                    }
                    if let Some(grant) = parsed["grant_id"].as_str() {
                        self.claude_post_grants
                            .lock()
                            .unwrap()
                            .push(grant.to_owned());
                    }
                }
                self.claude_posts.fetch_add(1, Ordering::SeqCst);
                if self.gate_claude_post.load(Ordering::SeqCst) {
                    self.claude_post_started.notify_one();
                    self.claude_post_release.notified().await;
                }
                let override_status = self.claude_status_override.load(Ordering::SeqCst);
                if override_status != 0 {
                    (
                        override_status,
                        json!({"error": format!("status {override_status} {CLAUDE_CANARY_A}")}),
                    )
                } else if self.claude_rate_limited.load(Ordering::SeqCst) {
                    (
                        429,
                        json!({"error": format!("rate limited {CLAUDE_CANARY_A}")}),
                    )
                } else {
                    self.claude_a_redeemed.store(true, Ordering::SeqCst);
                    if !self.freeze_clock.load(Ordering::SeqCst) {
                        self.now.fetch_add(1_000, Ordering::SeqCst);
                    }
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
                    self.hub_redeem_ids
                        .lock()
                        .unwrap()
                        .push(payload["data"].as_str().unwrap_or("").to_owned());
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
                    if idx == "idx-a"
                        && self.hub_a_redeemed.load(Ordering::SeqCst)
                        && self.gate_hub_refresh.load(Ordering::SeqCst)
                    {
                        self.hub_refresh_started.notify_one();
                        self.hub_refresh_release.notified().await;
                    }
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
                if self.hang_reset_quota.load(Ordering::SeqCst) {
                    std::future::pending::<()>().await;
                }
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
        if is_a
            && self.claude_a_redeemed.load(Ordering::SeqCst)
            && self.gate_claude_refresh.load(Ordering::SeqCst)
        {
            self.claude_refresh_started.notify_one();
            self.claude_refresh_release.notified().await;
        }
        let redeemed = is_a && self.claude_a_redeemed.load(Ordering::SeqCst);
        if redeemed {
            let slow_ms = self.slow_probe_ms.load(Ordering::SeqCst);
            if slow_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(slow_ms)).await;
            }
        }
        let drop_usage = redeemed && self.fail_usage_after_redeem.load(Ordering::SeqCst);
        let used = if redeemed { 0 } else { 100 };
        let mut reply = json!({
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
        });
        if drop_usage {
            reply.as_object_mut().unwrap().remove("usage");
        }
        Ok(Sensitive::new(reply))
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

#[tokio::test]
async fn cancelled_or_disconnected_leader_never_lets_waiter_or_reconnect_double_spend() {
    use std::time::Duration;
    const SEC5: Duration = Duration::from_secs(5);
    const CLAUDE: &str = "provider.consumeResetCredit";
    let claude_a_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});
    let hub_in =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});

    // P1: A disconnects mid-POST while B waits behind it -> 1 POST, B gets alreadyRedeemed.
    {
        let server = TestServer::start().await;
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        server
            .effects
            .gate_claude_post
            .store(true, Ordering::SeqCst);
        a.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::timeout(SEC5, server.effects.claude_post_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        drop(a);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.effects.claude_posts.load(Ordering::SeqCst),
            1,
            "P1: waiter must not send a second POST when leader disconnects"
        );
        server.effects.claude_post_release.notify_one();
        let reply = ok(tokio::time::timeout(SEC5, b.wait_exit(bid)).await.unwrap());
        assert_eq!(reply["outcome"], "alreadyRedeemed");
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        drop((b, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // P2: A sends RPC Interrupt mid-POST while B waits -> 1 POST, B gets alreadyRedeemed.
    {
        let server = TestServer::start().await;
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        server
            .effects
            .gate_claude_post
            .store(true, Ordering::SeqCst);
        let aid = a.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::timeout(SEC5, server.effects.claude_post_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        a.client.interrupt(&aid);
        a.flush().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.effects.claude_posts.load(Ordering::SeqCst),
            1,
            "P2: RPC Interrupt must not abort server-owned redemption or let waiter re-POST"
        );
        server.effects.claude_post_release.notify_one();
        let reply = ok(tokio::time::timeout(SEC5, b.wait_exit(bid)).await.unwrap());
        assert_eq!(reply["outcome"], "alreadyRedeemed");
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        drop((a, b, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // P3: A disconnects mid-refresh (after POST succeeded) while B waits -> 1 POST, B gets alreadyRedeemed.
    {
        let server = TestServer::start().await;
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        server.effects.keep_grant.store(true, Ordering::SeqCst);
        server
            .effects
            .gate_claude_refresh
            .store(true, Ordering::SeqCst);
        a.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::timeout(SEC5, server.effects.claude_refresh_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(a);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.effects.claude_posts.load(Ordering::SeqCst),
            1,
            "P3: disconnect during refresh must not trigger a second POST"
        );
        server
            .effects
            .gate_claude_refresh
            .store(false, Ordering::SeqCst);
        server.effects.claude_refresh_release.notify_one();
        let reply = ok(tokio::time::timeout(SEC5, b.wait_exit(bid)).await.unwrap());
        assert_eq!(reply["outcome"], "alreadyRedeemed");
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        drop((b, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // P4: Hub leader disconnects mid-POST while B waits -> 1 hub POST, B gets alreadyRedeemed.
    {
        let server = TestServer::start().await;
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        server.effects.gate_hub_post.store(true, Ordering::SeqCst);
        a.start_call(CLAUDE, hub_in()).await;
        tokio::time::timeout(SEC5, server.effects.hub_post_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(CLAUDE, hub_in()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        drop(a);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            server.effects.hub_redeem_posts.load(Ordering::SeqCst),
            1,
            "P4: hub waiter must not re-POST after leader disconnect"
        );
        server.effects.hub_post_release.notify_one();
        let reply = ok(tokio::time::timeout(SEC5, b.wait_exit(bid)).await.unwrap());
        assert_eq!(reply["outcome"], "alreadyRedeemed");
        assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 1);
        drop((b, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // P5: Leader disconnects mid-POST, reconnects immediately and retries -> 1 POST total.
    {
        let server = TestServer::start().await;
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut a = server.admin_session().await;
        server
            .effects
            .gate_claude_post
            .store(true, Ordering::SeqCst);
        a.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::timeout(SEC5, server.effects.claude_post_started.notified())
            .await
            .unwrap();
        drop(a);
        let mut a2 = server.admin_session().await;
        let a2id = a2.start_call(CLAUDE, claude_a_in()).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        server.effects.claude_post_release.notify_one();
        let reply = ok(tokio::time::timeout(SEC5, a2.wait_exit(a2id))
            .await
            .unwrap());
        assert_eq!(reply["outcome"], "alreadyRedeemed");
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
        drop((a2, admin));
        server.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn p6_p7_unconfirmed_refresh_publishes_snapshot_and_distinct_credits_queue() {
    use std::time::Duration;
    const SEC5: Duration = Duration::from_secs(5);
    const CLAUDE: &str = "provider.consumeResetCredit";

    // P6: Applied but refresh unconfirmed (frozen clock) still publishes the updated snapshot
    // so stale windows and credits do not linger.
    {
        let server = TestServer::start().await;
        let mut watch = server.admin_session().await;
        watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
        let _snap = watch.chunk().await;
        let _srcs = watch.chunk().await;

        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        server.effects.freeze_clock.store(true, Ordering::SeqCst);
        let err = failure_value(
            tokio::time::timeout(
                Duration::from_secs(20),
                admin.call(
                    CLAUDE,
                    json!({"instanceId": "claude-a", "creditId": "grant-a"}),
                ),
            )
            .await
            .unwrap(),
        );
        assert_eq!(err["_tag"], "ProviderSetupError");
        assert!(
            err["detail"]
                .as_str()
                .unwrap()
                .contains("could not confirm")
        );

        let mut saw_cleared = false;
        while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.chunk()).await {
            if event["type"] == "providerStatuses"
                && let Some(p) = event["payload"]["providers"]
                    .as_array()
                    .and_then(|ps| ps.iter().find(|p| p["instanceId"] == "claude-a"))
                && p["usageLimits"]["windows"][0]["usedPercent"] == 0
                && (p["usageLimits"]["resetCredits"].is_null()
                    || p["usageLimits"]["resetCredits"]["availableCount"] == 0)
            {
                saw_cleared = true;
                break;
            }
        }
        assert!(
            saw_cleared,
            "P6: unconfirmed refresh must still publish updated snapshot clearing stale limits/credits"
        );
        drop((watch, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // P7: Concurrent requests for two different credits on the same account queue and both apply.
    {
        let server = TestServer::start().await;
        server
            .effects
            .has_weekly_grant
            .store(true, Ordering::SeqCst);
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);

        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        server
            .effects
            .gate_claude_post
            .store(true, Ordering::SeqCst);
        let aid = a
            .start_call(
                CLAUDE,
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await;
        tokio::time::timeout(SEC5, server.effects.claude_post_started.notified())
            .await
            .unwrap();
        let bid = b
            .start_call(
                CLAUDE,
                json!({"instanceId": "claude-a", "creditId": "grant-a-weekly"}),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        server
            .effects
            .gate_claude_post
            .store(false, Ordering::SeqCst);
        server.effects.claude_post_release.notify_one();

        let ea = ok(tokio::time::timeout(SEC5, a.wait_exit(aid)).await.unwrap());
        let eb = ok(tokio::time::timeout(SEC5, b.wait_exit(bid)).await.unwrap());
        assert_eq!(ea["outcome"], "reset");
        assert_eq!(eb["outcome"], "reset");
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 2);
        assert_eq!(
            *server.effects.claude_post_grants.lock().unwrap(),
            vec!["grant-a".to_owned(), "grant-a-weekly".to_owned()]
        );
        drop((a, b, admin));
        server.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn p8_hub_slow_reset_quota_still_returns_reset_with_warning_and_publishes_snapshot() {
    use std::time::Duration;
    let server = TestServer::start().await;
    let mut watch = server.admin_session().await;
    watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
    let _snap = watch.chunk().await;
    let _srcs = watch.chunk().await;

    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);
    server
        .effects
        .hang_reset_quota
        .store(true, Ordering::SeqCst);

    let reply = ok(tokio::time::timeout(
        Duration::from_secs(30),
        admin.call(
            "provider.consumeResetCredit",
            json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"}),
        ),
    )
    .await
    .unwrap());
    assert_eq!(reply["outcome"], "reset");
    assert!(
        reply["warning"]
            .as_str()
            .is_some_and(|w| w.contains("cooldown")),
        "P8: expected cooldown warning, got {reply}"
    );
    assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.effects.hub_reset_quota_posts.load(Ordering::SeqCst),
        1
    );

    let mut saw_hub_update = false;
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.chunk()).await {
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
        "P8: slow cooldown clear must still publish refreshed hub snapshot"
    );
    drop((watch, admin));
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn p9_p10_p11_revoked_session_hostile_ids_and_status_key_reuse() {
    use std::time::Duration;
    const SEC5: Duration = Duration::from_secs(5);
    const CLAUDE: &str = "provider.consumeResetCredit";

    let server = TestServer::start().await;
    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    // P9: Revoked session cannot use existing socket, pre-revocation ticket, or mint new ticket.
    {
        let http = reqwest::Client::new();
        let grant: Value = http
            .post(format!("{}/api/auth/pairing-token", server.origin))
            .header("cookie", &server.admin_cookie)
            .json(&json!({"scopes": ["orchestration:read", "providers:manage"]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let paired = http
            .post(format!("{}/api/auth/browser-session", server.origin))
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
        let mut open = RpcSession::connect(server.runtime.address, &cookie).await;
        let spare: Value = http
            .post(format!("{}/api/auth/websocket-ticket/rpc", server.origin))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let revoked = http
            .post(format!("{}/api/auth/clients/revoke-others", server.origin))
            .header("cookie", &server.admin_cookie)
            .header("content-type", "application/json")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(revoked.status(), 200);
        tokio::time::sleep(Duration::from_millis(100)).await;

        let _ = open.client.start(
            CLAUDE,
            json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            CallKind::Unary,
        );
        while let Some(m) = open.client.pop_outgoing() {
            if let Frame::Text(t) = t3_rpc::codec::encode(&m).unwrap() {
                let _ = open.socket.send(Message::Text(t.into())).await;
            }
        }
        let next = tokio::time::timeout(SEC5, open.socket.next())
            .await
            .unwrap();
        assert!(
            matches!(next, None | Some(Ok(Message::Close(_))) | Some(Err(_))),
            "P9: revoked socket must close, got {next:?}"
        );
        let old_ticket = tokio_tungstenite::connect_async(format!(
            "ws://{}/ws?orchestrationProtocol=2&wsTicket={}",
            server.runtime.address,
            spare["ticket"].as_str().unwrap()
        ))
        .await;
        assert!(old_ticket.is_err(), "P9: pre-revocation ticket must fail");
        let fresh = http
            .post(format!("{}/api/auth/websocket-ticket/rpc", server.origin))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(fresh.status(), 401);
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);
    }

    // P10: Hostile / unknown Claude and hub credit IDs send 0 upstream POSTs, and same-socket
    // double press sends only 1 POST.
    {
        for hostile in [
            json!({"instanceId": "claude-a", "creditId": "../../x"}),
            json!({"instanceId": "claude-a", "creditId": "not-a-real-grant"}),
            json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "../../x"}),
            json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "not-a-real-credit"}),
        ] {
            let _ = admin.call(CLAUDE, hostile).await;
        }
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);
        assert_eq!(server.effects.hub_redeem_posts.load(Ordering::SeqCst), 0);

        server.effects.keep_grant.store(true, Ordering::SeqCst);
        server
            .effects
            .gate_claude_post
            .store(true, Ordering::SeqCst);
        let first = admin
            .start_call(
                CLAUDE,
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await;
        tokio::time::timeout(SEC5, server.effects.claude_post_started.notified())
            .await
            .unwrap();
        let second = admin
            .start_call(
                CLAUDE,
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        server
            .effects
            .gate_claude_post
            .store(false, Ordering::SeqCst);
        server.effects.claude_post_release.notify_one();
        let mut outcomes = vec![];
        while outcomes.len() < 2 {
            if let CallEvent::Exit { id, exit } = admin.event().await
                && (id == first || id == second)
            {
                outcomes.push(ok(exit)["outcome"].as_str().unwrap().to_owned());
            }
        }
        outcomes.sort();
        assert_eq!(outcomes, vec!["alreadyRedeemed", "reset"]);
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 1);
    }

    // P11: Upstream status codes 500/302/307 retain idempotency key (unsettled), 401/403 clear it
    // (settled), and never leak canaries.
    {
        server.effects.claude_post_keys.lock().unwrap().clear();
        for status in [500u16, 302, 307, 401, 403] {
            server
                .effects
                .claude_status_override
                .store(status, Ordering::SeqCst);
            let err = failure_value(
                admin
                    .call(
                        CLAUDE,
                        json!({"instanceId": "claude-a", "creditId": "grant-a"}),
                    )
                    .await,
            );
            assert_eq!(err["_tag"], "ProviderSetupError");
            assert!(!err.to_string().contains(CLAUDE_CANARY_A));
        }
        server
            .effects
            .claude_status_override
            .store(0, Ordering::SeqCst);
        let final_ok = ok(admin
            .call(
                CLAUDE,
                json!({"instanceId": "claude-a", "creditId": "grant-a"}),
            )
            .await);
        assert_eq!(final_ok["outcome"], "reset");

        let keys = server.effects.claude_post_keys.lock().unwrap();
        assert_eq!(keys.len(), 6);
        // 500, 302, 307, and 401 all saw the same unsettled key; 401 settled -> 403 got new key ->
        // 403 settled -> 200 got new key.
        assert_eq!(keys[0], keys[1], "500 must retain key");
        assert_eq!(keys[1], keys[2], "302 must retain key");
        assert_eq!(keys[2], keys[3], "307 must retain key");
        assert_ne!(keys[3], keys[4], "401 is settled and must clear key");
        assert_ne!(keys[4], keys[5], "403 is settled and must clear key");
    }

    drop(admin);
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn n11_n13_managed_policy_and_disabled_instance_refuse_redemption_with_zero_posts() {
    // N11: Managed policy allowing only codex blocks claude-a redemption with 0 POSTs.
    {
        let policy = json!({
            "schemaVersion": 1,
            "organization": "Acme",
            "limits": {
                "providers": {
                    "allowedDrivers": ["codex"]
                }
            }
        });
        let server = TestServer::start_with_options(Some(policy), false).await;
        let mut admin = server.admin_session().await;
        let err = failure_value(
            admin
                .call(
                    "provider.consumeResetCredit",
                    json!({"instanceId": "claude-a", "creditId": "grant-a"}),
                )
                .await,
        );
        assert_eq!(err["_tag"], "ProviderSetupError");
        assert!(err["detail"].as_str().unwrap().contains("disabled"));
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);
        drop(admin);
        server.runtime.shutdown().await.unwrap();
    }

    // N13a/b: Disabled provider instance refuses redemption with 0 POSTs.
    {
        let server = TestServer::start_with_options(None, true).await;
        let mut admin = server.admin_session().await;
        let err = failure_value(
            admin
                .call(
                    "provider.consumeResetCredit",
                    json!({"instanceId": "claude-a", "creditId": "grant-a"}),
                )
                .await,
        );
        assert_eq!(err["_tag"], "ProviderSetupError");
        assert!(err["detail"].as_str().unwrap().contains("disabled"));
        assert_eq!(server.effects.claude_posts.load(Ordering::SeqCst), 0);
        drop(admin);
        server.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn r3_matrix_cancel_with_waiter_sends_single_post() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    const S5: Duration = Duration::from_secs(5);
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});
    let hub_a =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});

    for hub in [false, true] {
        for interrupt in [false, true] {
            for during_refresh in [false, true] {
                let server = TestServer::start().await;
                let mut admin = server.admin_session().await;
                ok(admin
                    .call("server.refreshProviders", json!({"fresh": true}))
                    .await);
                let fx = server.effects.clone();
                let (gate, started, release) = match (hub, during_refresh) {
                    (false, false) => (
                        &fx.gate_claude_post,
                        &fx.claude_post_started,
                        &fx.claude_post_release,
                    ),
                    (false, true) => (
                        &fx.gate_claude_refresh,
                        &fx.claude_refresh_started,
                        &fx.claude_refresh_release,
                    ),
                    (true, false) => (
                        &fx.gate_hub_post,
                        &fx.hub_post_started,
                        &fx.hub_post_release,
                    ),
                    (true, true) => (
                        &fx.gate_hub_refresh,
                        &fx.hub_refresh_started,
                        &fx.hub_refresh_release,
                    ),
                };
                if !hub {
                    fx.keep_grant.store(true, Ordering::SeqCst);
                }
                gate.store(true, Ordering::SeqCst);
                let mut a = server.admin_session().await;
                let mut b = server.admin_session().await;
                let aid = a
                    .start_call(RPC, if hub { hub_a() } else { claude_in() })
                    .await;
                tokio::time::timeout(S5, started.notified()).await.unwrap();
                let bid = b
                    .start_call(RPC, if hub { hub_a() } else { claude_in() })
                    .await;
                tokio::time::sleep(Duration::from_millis(150)).await;
                if interrupt {
                    a.client.interrupt(&aid);
                    a.flush().await;
                } else {
                    drop(a);
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
                let expected = if hub { (0, 1) } else { (1, 0) };
                assert_eq!(
                    (
                        fx.claude_posts.load(Ordering::SeqCst),
                        fx.hub_redeem_posts.load(Ordering::SeqCst)
                    ),
                    expected,
                    "MATRIX mid hub={hub} interrupt={interrupt} refresh={during_refresh}"
                );
                gate.store(false, Ordering::SeqCst);
                release.notify_one();
                let reply = ok(
                    tokio::time::timeout(Duration::from_secs(20), b.wait_exit(bid))
                        .await
                        .unwrap(),
                );
                assert_eq!(
                    reply["outcome"], "alreadyRedeemed",
                    "MATRIX outcome hub={hub} interrupt={interrupt} refresh={during_refresh}"
                );
                assert_eq!(
                    (
                        fx.claude_posts.load(Ordering::SeqCst),
                        fx.hub_redeem_posts.load(Ordering::SeqCst)
                    ),
                    expected,
                    "MATRIX end hub={hub} interrupt={interrupt} refresh={during_refresh}"
                );
                drop((b, admin));
                server.runtime.shutdown().await.unwrap();
            }
        }
    }
}

#[tokio::test]
async fn r3_cancelled_queued_redemptions_never_send_after_leader_finishes() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    const S5: Duration = Duration::from_secs(5);
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});
    let weekly_in = || json!({"instanceId": "claude-a", "creditId": "grant-a-weekly"});
    let hub_a =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});
    let hub_b =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-b.json", "creditId": "credit-b"});

    // Claude queued distinct credit cancelled via disconnect or Interrupt -> 1 POST total.
    for interrupt in [false, true] {
        let server = TestServer::start().await;
        let fx = server.effects.clone();
        fx.has_weekly_grant.store(true, Ordering::SeqCst);
        fx.keep_grant.store(true, Ordering::SeqCst);
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        fx.gate_claude_post.store(true, Ordering::SeqCst);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        let aid = a.start_call(RPC, claude_in()).await;
        tokio::time::timeout(S5, fx.claude_post_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(RPC, weekly_in()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if interrupt {
            b.client.interrupt(&bid);
            b.flush().await;
        } else {
            drop(b);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        fx.gate_claude_post.store(false, Ordering::SeqCst);
        fx.claude_post_release.notify_one();
        let reply_a = ok(tokio::time::timeout(S5, a.wait_exit(aid)).await.unwrap());
        assert_eq!(reply_a["outcome"], "reset");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            fx.claude_posts.load(Ordering::SeqCst),
            1,
            "Finding 2 (Claude interrupt={interrupt}): cancelled queued grant must send 0 POSTs"
        );
        assert_eq!(
            *fx.claude_post_grants.lock().unwrap(),
            vec!["grant-a".to_owned()]
        );
        drop((a, admin));
        server.runtime.shutdown().await.unwrap();
    }

    // Hub queued distinct account cancelled via disconnect or Interrupt -> 1 hub POST total.
    for interrupt in [false, true] {
        let server = TestServer::start().await;
        let fx = server.effects.clone();
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        fx.gate_hub_post.store(true, Ordering::SeqCst);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        let aid = a.start_call(RPC, hub_a()).await;
        tokio::time::timeout(S5, fx.hub_post_started.notified())
            .await
            .unwrap();
        let bid = b.start_call(RPC, hub_b()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        if interrupt {
            b.client.interrupt(&bid);
            b.flush().await;
        } else {
            drop(b);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        fx.gate_hub_post.store(false, Ordering::SeqCst);
        fx.hub_post_release.notify_one();
        let reply_a = ok(tokio::time::timeout(S5, a.wait_exit(aid)).await.unwrap());
        assert_eq!(reply_a["outcome"], "reset");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            fx.hub_redeem_posts.load(Ordering::SeqCst),
            1,
            "Finding 2 (Hub interrupt={interrupt}): cancelled queued hub redemption must send 0 POSTs"
        );
        drop((a, admin));
        server.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn r3_shutdown_cancels_queued_and_stops_in_flight_redemptions() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    const S5: Duration = Duration::from_secs(5);
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});
    let weekly_in = || json!({"instanceId": "claude-a", "creditId": "grant-a-weekly"});
    let hub_a =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});
    let hub_b =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-b.json", "creditId": "credit-b"});

    for hub in [false, true] {
        let server = TestServer::start().await;
        let fx = server.effects.clone();
        if !hub {
            fx.has_weekly_grant.store(true, Ordering::SeqCst);
            fx.keep_grant.store(true, Ordering::SeqCst);
        }
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let (gate, started, release) = if hub {
            (
                &fx.gate_hub_post,
                &fx.hub_post_started,
                &fx.hub_post_release,
            )
        } else {
            (
                &fx.gate_claude_post,
                &fx.claude_post_started,
                &fx.claude_post_release,
            )
        };
        gate.store(true, Ordering::SeqCst);
        let mut a = server.admin_session().await;
        let mut b = server.admin_session().await;
        a.start_call(RPC, if hub { hub_a() } else { claude_in() })
            .await;
        tokio::time::timeout(S5, started.notified()).await.unwrap();
        b.start_call(RPC, if hub { hub_b() } else { weekly_in() })
            .await;
        tokio::time::sleep(Duration::from_millis(200)).await;

        let TestServer { runtime, _temp, .. } = server;
        let started_at = std::time::Instant::now();
        let shut = tokio::time::timeout(Duration::from_secs(15), runtime.shutdown())
            .await
            .expect("shutdown must finish within bounded grace");
        shut.expect("shutdown ok");
        let elapsed = started_at.elapsed();
        assert!(
            elapsed >= Duration::from_millis(4_500),
            "Finding 4 (F4d, hub={hub}): shutdown with a stuck in-flight redemption must wait the ~5s grace (2s server close + 3s domain grace), took {elapsed:?}"
        );
        let expected = if hub { (0, 1) } else { (1, 0) };
        assert_eq!(
            (
                fx.claude_posts.load(Ordering::SeqCst),
                fx.hub_redeem_posts.load(Ordering::SeqCst)
            ),
            expected,
            "Finding 4 (hub={hub}): posts at shutdown return"
        );
        gate.store(false, Ordering::SeqCst);
        release.notify_one();
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            (
                fx.claude_posts.load(Ordering::SeqCst),
                fx.hub_redeem_posts.load(Ordering::SeqCst)
            ),
            expected,
            "Finding 4 (hub={hub}): queued redemption must never POST after shutdown() returns"
        );
        assert!(
            !if hub {
                fx.hub_a_redeemed.load(Ordering::SeqCst)
            } else {
                fx.claude_a_redeemed.load(Ordering::SeqCst)
            },
            "Finding 4 (hub={hub}): stuck in-flight task must be aborted by shutdown() before return, not continue after gate release"
        );
        drop((a, b, admin, _temp));
    }
}

#[tokio::test]
async fn r3_unconfirmed_usage_read_failure_clears_stale_credits_and_blocks_second_spend() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});

    for keep_grant in [false, true] {
        let server = TestServer::start().await;
        let fx = server.effects.clone();
        let mut admin = server.admin_session().await;
        ok(admin
            .call("server.refreshProviders", json!({"fresh": true}))
            .await);
        let mut watch = server.admin_session().await;
        watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
        let _ = watch.chunk().await;
        let _ = watch.chunk().await;

        fx.keep_grant.store(keep_grant, Ordering::SeqCst);
        fx.fail_usage_after_redeem.store(true, Ordering::SeqCst);

        let err = failure_value(
            tokio::time::timeout(Duration::from_secs(20), admin.call(RPC, claude_in()))
                .await
                .unwrap(),
        );
        assert_eq!(err["_tag"], "ProviderSetupError");
        assert!(
            err["detail"]
                .as_str()
                .unwrap()
                .contains("The reset was applied, but Claude could not confirm"),
            "STALE keep_grant={keep_grant}: expected ClaudeRefreshFailed, got {err}"
        );

        let mut published_cleared = false;
        while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.chunk()).await {
            if event["type"] == "providerStatuses"
                && let Some(p) = event["payload"]["providers"]
                    .as_array()
                    .and_then(|ps| ps.iter().find(|p| p["instanceId"] == "claude-a"))
                && p["usageLimits"]["resetCredits"].is_null()
            {
                published_cleared = true;
                break;
            }
        }
        assert!(
            published_cleared,
            "Finding 3 / Z01 (keep_grant={keep_grant}): published providerStatuses must clear resetCredits"
        );

        let cfg = ok(admin.call("server.getConfig", json!({})).await);
        let claude_cfg = cfg["providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["instanceId"] == "claude-a")
            .unwrap();
        assert!(
            claude_cfg["usageLimits"]["resetCredits"].is_null(),
            "Finding 3 / Z01 (keep_grant={keep_grant}): getConfig must clear resetCredits, got {}",
            claude_cfg["usageLimits"]
        );

        let second = ok(
            tokio::time::timeout(Duration::from_secs(5), admin.call(RPC, claude_in()))
                .await
                .unwrap(),
        );
        assert_eq!(second["outcome"], "noCredit");
        assert_eq!(
            fx.claude_posts.load(Ordering::SeqCst),
            1,
            "Finding 3 (keep_grant={keep_grant}): second press must send 0 extra POSTs"
        );
        drop((watch, admin));
        server.runtime.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn r3_slow_post_reset_refresh_reports_refresh_failed_and_clears_credits() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});

    let server = TestServer::start().await;
    let fx = server.effects.clone();
    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);
    let mut watch = server.admin_session().await;
    watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
    let _ = watch.chunk().await;
    let _ = watch.chunk().await;

    fx.keep_grant.store(true, Ordering::SeqCst);
    fx.fail_usage_after_redeem.store(true, Ordering::SeqCst);
    fx.slow_probe_ms.store(23_000, Ordering::SeqCst);

    let started = std::time::Instant::now();
    let err = failure_value(
        tokio::time::timeout(Duration::from_secs(80), admin.call(RPC, claude_in()))
            .await
            .expect("Finding 1: slow refresh must finish at 60s refresh deadline, not 90s"),
    );
    assert!(
        started.elapsed() < Duration::from_secs(75),
        "Finding 1: elapsed {:?}",
        started.elapsed()
    );
    assert_eq!(err["_tag"], "ProviderSetupError");
    assert!(
        err["detail"]
            .as_str()
            .unwrap()
            .contains("The reset was applied, but Claude could not confirm"),
        "Finding 1 (SLOW): expected ClaudeRefreshFailed (never Unconfirmed), got {err}"
    );

    let mut published_cleared = false;
    while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.chunk()).await {
        if event["type"] == "providerStatuses"
            && let Some(p) = event["payload"]["providers"]
                .as_array()
                .and_then(|ps| ps.iter().find(|p| p["instanceId"] == "claude-a"))
            && p["usageLimits"]["resetCredits"].is_null()
        {
            published_cleared = true;
            break;
        }
    }
    assert!(
        published_cleared,
        "Finding 1 (SLOW): slow refresh timeout must still publish cleared resetCredits"
    );

    let cfg = ok(admin.call("server.getConfig", json!({})).await);
    let claude_cfg = cfg["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["instanceId"] == "claude-a")
        .unwrap();
    assert!(claude_cfg["usageLimits"]["resetCredits"].is_null());

    fx.slow_probe_ms.store(0, Ordering::SeqCst);
    let second = ok(
        tokio::time::timeout(Duration::from_secs(5), admin.call(RPC, claude_in()))
            .await
            .unwrap(),
    );
    assert_eq!(second["outcome"], "noCredit");
    assert_eq!(fx.claude_posts.load(Ordering::SeqCst), 1);

    drop((watch, admin));
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn r3_hub_redeem_ids_are_deterministic_across_retries() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    let hub_a =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});

    let server = TestServer::start().await;
    let fx = server.effects.clone();
    let mut admin = server.admin_session().await;
    ok(admin
        .call("server.refreshProviders", json!({"fresh": true}))
        .await);

    fx.gate_hub_post.store(true, Ordering::SeqCst);
    let first_err = failure_value(
        tokio::time::timeout(Duration::from_secs(30), admin.call(RPC, hub_a()))
            .await
            .unwrap(),
    );
    assert_eq!(first_err["_tag"], "UsageLimitSourceError");

    fx.gate_hub_post.store(false, Ordering::SeqCst);
    let second = ok(
        tokio::time::timeout(Duration::from_secs(10), admin.call(RPC, hub_a()))
            .await
            .unwrap(),
    );
    assert_eq!(second["outcome"], "reset");

    let bodies = fx.hub_redeem_ids.lock().unwrap().clone();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        bodies[0], bodies[1],
        "hub redeem_request_id must be deterministic across retries"
    );
    assert!(!bodies[0].is_empty());

    drop(admin);
    server.runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn r4_cancelled_caller_still_publishes_refreshed_snapshot() {
    use std::time::Duration;
    const RPC: &str = "provider.consumeResetCredit";
    const S5: Duration = Duration::from_secs(5);
    let claude_in = || json!({"instanceId": "claude-a", "creditId": "grant-a"});
    let hub_a =
        || json!({"sourceId": "fixture-hub", "accountId": "acct-a.json", "creditId": "credit-a"});

    // Finding 1: when the ONLY caller disconnects or sends Interrupt during post-reset refresh,
    // the detached task must still publish the refreshed snapshot to both the subscribed stream
    // AND `server.getConfig` (kills Z14, Z17, Z18 for Claude and verifies hub publication).
    for hub in [false, true] {
        for interrupt in [false, true] {
            let server = TestServer::start().await;
            let fx = server.effects.clone();
            let mut admin = server.admin_session().await;
            ok(admin
                .call("server.refreshProviders", json!({"fresh": true}))
                .await);
            let mut watch = server.admin_session().await;
            watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
            let _ = watch.chunk().await;
            let _ = watch.chunk().await;

            let (gate, started, release) = if hub {
                (
                    &fx.gate_hub_refresh,
                    &fx.hub_refresh_started,
                    &fx.hub_refresh_release,
                )
            } else {
                (
                    &fx.gate_claude_refresh,
                    &fx.claude_refresh_started,
                    &fx.claude_refresh_release,
                )
            };
            gate.store(true, Ordering::SeqCst);

            let mut caller = server.admin_session().await;
            let call_id = caller
                .start_call(RPC, if hub { hub_a() } else { claude_in() })
                .await;
            tokio::time::timeout(S5, started.notified()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            if interrupt {
                caller.client.interrupt(&call_id);
                caller.flush().await;
            } else {
                drop(caller);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;

            gate.store(false, Ordering::SeqCst);
            release.notify_one();

            let mut published_claude: Option<Value> = None;
            let mut published_hub: Option<Value> = None;
            while let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.chunk()).await
            {
                if event["type"] == "providerStatuses"
                    && let Some(p) = event["payload"]["providers"]
                        .as_array()
                        .and_then(|ps| ps.iter().find(|p| p["instanceId"] == "claude-a"))
                {
                    published_claude = Some(p["usageLimits"].clone());
                }
                if event["type"] == "usageLimitSourcesUpdated"
                    && let Some(a) = event["payload"]["sources"]
                        .as_array()
                        .and_then(|ss| ss.iter().find(|s| s["id"] == "fixture-hub"))
                        .and_then(|s| s["accounts"].as_array())
                        .and_then(|aa| aa.iter().find(|a| a["id"] == "acct-a.json"))
                {
                    published_hub = Some(a["usageLimits"].clone());
                }
            }

            if hub {
                let stream_limits = published_hub.unwrap_or_else(|| {
                    panic!(
                        "Finding 1 (hub interrupt={interrupt}): expected usageLimitSourcesUpdated stream event after caller cancel"
                    )
                });
                assert_eq!(stream_limits["windows"][0]["usedPercent"], 0);
                assert!(
                    stream_limits["resetCredits"].is_null()
                        || stream_limits["resetCredits"]["availableCount"] == 0,
                    "hub stream credits not cleared: {stream_limits}"
                );
                // A fresh subscriber connecting after the cancel must also see the updated stored
                // hub snapshot immediately (hub equivalent of `getConfig`).
                let mut fresh_watch = server.admin_session().await;
                fresh_watch.subscribe("subscribeServerConfig", json!({"usageLimitSources": true}));
                let _snap = fresh_watch.chunk().await;
                let fresh_sources = fresh_watch.chunk().await;
                let fresh_hub = fresh_sources["payload"]["sources"]
                    .as_array()
                    .and_then(|ss| ss.iter().find(|s| s["id"] == "fixture-hub"))
                    .and_then(|s| s["accounts"].as_array())
                    .and_then(|aa| aa.iter().find(|a| a["id"] == "acct-a.json"))
                    .expect("fixture-hub acct-a.json in fresh subscribeServerConfig snapshot");
                assert_eq!(fresh_hub["usageLimits"]["windows"][0]["usedPercent"], 0);
                assert!(
                    fresh_hub["usageLimits"]["resetCredits"].is_null()
                        || fresh_hub["usageLimits"]["resetCredits"]["availableCount"] == 0,
                    "hub stored snapshot credits not cleared: {}",
                    fresh_hub["usageLimits"]
                );
                assert_eq!(fx.hub_redeem_posts.load(Ordering::SeqCst), 1);
                drop(fresh_watch);
            } else {
                let cfg = ok(admin.call("server.getConfig", json!({})).await);
                let stream_limits = published_claude.unwrap_or_else(|| {
                    panic!(
                        "Finding 1 (Claude interrupt={interrupt}): expected providerStatuses stream event after caller cancel (kills Z14/Z17/Z18)"
                    )
                });
                assert_eq!(stream_limits["windows"][0]["usedPercent"], 0);
                assert!(
                    stream_limits["resetCredits"].is_null()
                        || stream_limits["resetCredits"]["availableCount"] == 0,
                    "Claude stream credits not cleared: {stream_limits}"
                );
                let cfg_claude = cfg["providers"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|p| p["instanceId"] == "claude-a")
                    .unwrap();
                assert_eq!(cfg_claude["usageLimits"]["windows"][0]["usedPercent"], 0);
                assert!(
                    cfg_claude["usageLimits"]["resetCredits"].is_null()
                        || cfg_claude["usageLimits"]["resetCredits"]["availableCount"] == 0,
                    "Claude getConfig credits not cleared (kills Z14/Z17/Z18): {}",
                    cfg_claude["usageLimits"]
                );
                assert_eq!(fx.claude_posts.load(Ordering::SeqCst), 1);
            }

            drop((watch, admin));
            server.runtime.shutdown().await.unwrap();
        }
    }
}
