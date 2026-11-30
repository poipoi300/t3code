//! An in-process environment server for connection-runtime tests.
//!
//! HTTP is routed by path; each WebSocket is a pair of channels served by `t3_rpc::AsyncServer`
//! on the test's own executor. Time is `FakePlatform`'s manual clock. The server records what a
//! client subscribed to and which subscriptions are still open, so tests assert on what the
//! client leaves running, not on its internals.
#![allow(dead_code, clippy::unwrap_used)]

use futures::{
    FutureExt, SinkExt, StreamExt,
    channel::mpsc,
    executor::{LocalPool, LocalSpawner},
    future::LocalBoxFuture,
    stream::LocalBoxStream,
    task::LocalSpawnExt,
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    rc::{Rc, Weak},
};
use t3_client::{
    platform::*,
    testing::FakePlatform,
    types::{EnvironmentId, ThreadId},
};
use t3_contracts::rpc::RpcMethod;
use t3_rpc::{Exit, Frame, Handler, HandlerOutput, Request};

pub const ORIGIN: &str = "https://server.test";
/// The fake T3 Connect relay; its connect answer points at `ORIGIN`.
pub const RELAY: &str = "https://relay.test";
pub const ACCOUNT: &str = "account";

/// A cloud session token for `account`, as the host's account store hands it out.
pub fn cloud_token(account: &str) -> String {
    use base64::Engine;
    format!(
        "e30.{}.sig",
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&json!({"sub": account, "exp": 4_102_444_800u64})).unwrap())
    )
}

/// The host's DPoP public key and its RFC 7638 thumbprint.
pub fn dpop_key() -> (Value, String) {
    use base64::Engine;
    use sha2::Digest;
    let encode = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let jwk = json!({"crv":"P-256","kty":"EC","x":encode(&[1; 32]),"y":encode(&[2; 32])});
    let thumbprint = encode(&sha2::Sha256::digest(serde_json::to_vec(&jwk).unwrap()));
    (jwk, thumbprint)
}

pub fn ssh_target(alias: &str) -> Value {
    json!({"alias": alias, "hostname": format!("{alias}.example"), "username": "dev", "port": null})
}

fn ssh_bootstrap(alias: &str) -> Value {
    json!({"target": ssh_target(alias), "httpBaseUrl": ORIGIN, "wsBaseUrl": "wss://server.test", "pairingToken": null, "remoteServerKind": "managed"})
}

fn relay_endpoint() -> Value {
    json!({"httpBaseUrl": ORIGIN, "wsBaseUrl": "wss://server.test", "providerKind": "cloudflare_tunnel"})
}

fn form_value(body: &[u8], name: &str) -> Option<String> {
    url::form_urlencoded::parse(body)
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// The relay's protocol surface the client uses: token exchange, list, status, connect.
fn relay_response(server: &FakeServer, request: &HttpRequest, path: &str) -> HttpResponse {
    let environment = server.environment.clone();
    server
        .state
        .borrow_mut()
        .relay
        .push(format!("{} {path}", request.method));
    let connect = format!("/v1/environments/{environment}/connect");
    let status = format!("/v1/environments/{environment}/status");
    let listed = server
        .state
        .borrow()
        .relay_listed_endpoint
        .clone()
        .unwrap_or_else(relay_endpoint);
    let connected = server
        .state
        .borrow()
        .relay_connect_endpoint
        .clone()
        .unwrap_or_else(|| listed.clone());
    let label = server
        .state
        .borrow()
        .relay_listed_label
        .clone()
        .unwrap_or_else(|| "Fake host".into());
    match (request.method.as_str(), path) {
        ("POST", "/v1/client/dpop-token") => response(
            200,
            json!({"access_token":"relay-access","issued_token_type":"urn:ietf:params:oauth:token-type:access_token","token_type":"DPoP","expires_in":3600,"scope": form_value(&request.body, "scope").unwrap_or_default()}),
        ),
        ("GET", "/v1/environments") => {
            let mut environments = vec![json!({
                "environmentId": environment, "label": label, "endpoint": listed, "linkedAt": NOW,
            })];
            if server.state.borrow().relay_other_environment {
                let other = server
                    .state
                    .borrow()
                    .relay_other_environment_id
                    .clone()
                    .unwrap_or_else(|| "other".into());
                environments.push(json!({
                    "environmentId": other, "label": "Other host", "endpoint": listed, "linkedAt": NOW,
                }));
            }
            response(200, json!({"environments": environments}))
        }
        ("POST", path) if path == status => response(
            200,
            json!({"environmentId": environment, "endpoint": listed, "status": "online", "checkedAt": NOW}),
        ),
        ("POST", path) if path == connect => {
            if server.state.borrow().relay_refuses {
                return response(
                    503,
                    json!({"_tag":"RelayEnvironmentEndpointUnavailableError","code":"environment_endpoint_unavailable","reason":"endpoint_request_failed","traceId":"relay-trace"}),
                );
            }
            response(
                200,
                json!({"environmentId": environment, "endpoint": connected, "credential": "relay-credential", "expiresAt": "2036-01-01T00:00:00.000Z"}),
            )
        }
        _ => response(404, json!({})),
    }
}
pub const NOW: &str = "2026-06-20T00:00:00.000Z";

type RpcOverride = Rc<dyn Fn(&Request) -> Option<HandlerOutput>>;

/// A secure write whose writer was dropped while it was held.
pub enum DetachedWrite {
    Write(Vec<StorageWrite>),
    Transaction(StorageTransaction),
}

/// Leaves a held write behind when its future is dropped, as the native platform's blocking
/// write keeps running after its caller is gone.
struct HeldWrite(Rc<FakeServer>, Option<DetachedWrite>);

impl Drop for HeldWrite {
    fn drop(&mut self) {
        if let Some(write) = self.1.take() {
            self.0.state.borrow_mut().detached_secure_writes.push(write);
        }
    }
}

#[derive(Default)]
pub struct ServerState {
    /// The next secure write or secure transaction waits for this.
    pub hold_secure_write: Option<futures::channel::oneshot::Receiver<()>>,
    /// Held writes whose futures were dropped, for a test to land later.
    pub detached_secure_writes: Vec<DetachedWrite>,
    pub extra_methods: Vec<(&'static str, t3_rpc::CallKind)>,
    pub extra_rpc: Option<RpcOverride>,
    pub sockets_opened: usize,
    pub sockets_open: usize,
    /// Every `subscribeThread` request, in order.
    pub thread_subscribes: Vec<String>,
    /// `subscribeThread` streams the server is still serving, by thread.
    pub open_threads: BTreeMap<String, usize>,
    pub shell_subscribes: usize,
    /// `getTurnDiff` requests answered.
    pub turn_diffs: usize,
    pub http: Vec<String>,
    /// Failure injection: HTTP and sockets fail as from an unreachable host.
    pub unreachable: bool,
    /// Failure injection: HTTP works but every WebSocket upgrade fails (a proxy without upgrade).
    pub refuse_sockets: bool,
    /// A transport still completing its close handshake after a server goes away.
    pub hold_socket_close: bool,
    pub socket_closes: usize,
    pub fail_device_preference_write: bool,
    pub refuse_catalog_save: bool,
    /// Failure injection: dispatches are received and never answered.
    pub hold_dispatches: bool,
    /// Failure injection: the host cannot produce random bytes.
    pub fail_random: bool,
    /// The server speaks an older orchestration protocol and can update itself.
    pub outdated: bool,
    /// The client's host has no presentation to give when pairing.
    pub anonymous: bool,
    /// The host is signed in to the cloud account `account` (identity, token, device id).
    pub signed_in: bool,
    /// Every request the fake relay at `RELAY` answered, as "METHOD /path".
    pub relay: Vec<String>,
    /// Failure injection: the relay refuses to connect this device to an environment.
    pub relay_refuses: bool,
    /// Every SSH host action, as "provision alias", "prepare alias", "disconnect alias".
    pub ssh: Vec<String>,
    /// `subscribeCommandOutput` requests answered, and how many are still being served.
    pub command_output_subscribes: usize,
    pub command_outputs_open: usize,
    /// The command keeps running: only the first frame is sent.
    pub command_running: bool,
    pub command_snapshot: Option<String>,
    /// Failure injection: secure records in this namespace fail to decrypt (disk damage, or a
    /// row from another install).
    pub undecryptable: Option<String>,
    /// With `undecryptable`, only records whose id contains this.
    pub undecryptable_record: Option<String>,
    /// `directEndpoints` the server announces in its config.
    pub direct_endpoints: Option<Value>,
    pub relay_listed_endpoint: Option<Value>,
    pub relay_connect_endpoint: Option<Value>,
    pub relay_listed_label: Option<String>,
    pub relay_other_environment: bool,
    /// The second environment's ID, when `relay_other_environment` lists one (`"other"`).
    pub relay_other_environment_id: Option<String>,
    pub environment_requests: Vec<(String, String)>,
    /// The Clerk account the host reports instead of `ACCOUNT` (a switch).
    pub host_account: Option<String>,
    /// The host's identity and token reads fail, as a session that is still loading does.
    pub host_session_fails: bool,
    /// The server ends each thread stream cleanly after its snapshot.
    pub thread_streams_end: bool,
    pub rpc_script: BTreeMap<String, std::collections::VecDeque<Result<Value, Value>>>,
    pub rpc_calls: Vec<(String, Value)>,
    pub thread_snapshots: BTreeMap<String, Value>,
    pub thread_updates: BTreeMap<String, mpsc::UnboundedReceiver<Vec<Value>>>,
    pub permissions: Option<Vec<String>>,
    /// Ends every socket the server holds, as a dropped connection does.
    hangups: Vec<mpsc::UnboundedSender<()>>,
}

pub struct FakeServer {
    pub environment: String,
    pub state: RefCell<ServerState>,
    /// The fake identity provider (`IDENTITY`), served beside the environment.
    pub identity: RefCell<IdentityState>,
    spawner: LocalSpawner,
}

/// The fake identity provider's address and the OAuth client it knows.
pub const IDENTITY: &str = "https://identity.test";
pub const IDENTITY_CLIENT: &str = "t3-test-client";

struct IssuedCode {
    client_id: String,
    redirect_uri: String,
    challenge: String,
    nonce: String,
    account: String,
}

/// An OAuth/OpenID provider: authorization-code grant with PKCE, and refresh tokens. The
/// public fields make it misbehave the way a real one or an attacker can.
#[derive(Default)]
pub struct IdentityState {
    codes: BTreeMap<String, IssuedCode>,
    refresh_tokens: BTreeMap<String, String>,
    counter: u64,
    /// The grant type of every token request, in order.
    pub requests: Vec<String>,
    /// The ID token carries this nonce instead of the request's.
    pub nonce_override: Option<String>,
    pub issuer_override: Option<String>,
    pub audience_override: Option<String>,
    /// The ID token carries this `azp` (authorized party); without it, none.
    pub azp: Option<String>,
    /// The access token's `sub`, instead of the signed-in account.
    pub access_account_override: Option<String>,
    /// Every token request fails with this status.
    pub fail_status: Option<u16>,
    pub unreachable: bool,
    /// A refresh token is no longer valid (`invalid_grant`).
    pub revoked: bool,
    /// Access token lifetime in seconds.
    pub lifetime_secs: Option<u64>,
    /// A refresh answers with a new refresh token.
    pub rotate_refresh: bool,
    /// The next token request waits for this before it is answered.
    pub hold_token_request: Option<futures::channel::oneshot::Receiver<()>>,
}

fn jwt(claims: Value) -> String {
    use base64::Engine;
    format!(
        "e30.{}.sig",
        base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap())
    )
}

impl FakeServer {
    /// What the provider's sign-in page does once `account` signs in: the callback address the
    /// browser is sent back to, from an authorize URL the client built.
    pub fn identity_authorize(&self, authorize_url: &str, account: &str) -> String {
        let url = url::Url::parse(authorize_url).unwrap();
        assert_eq!(url.origin().ascii_serialization(), IDENTITY);
        assert_eq!(url.path(), "/oauth/authorize");
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
                .unwrap_or_else(|| panic!("authorize URL has no {name}"))
        };
        assert_eq!(param("response_type"), "code");
        assert_eq!(param("code_challenge_method"), "S256");
        assert_eq!(param("client_id"), IDENTITY_CLIENT);
        let mut identity = self.identity.borrow_mut();
        identity.counter += 1;
        let code = format!("code-{}", identity.counter);
        identity.codes.insert(
            code.clone(),
            IssuedCode {
                client_id: param("client_id"),
                redirect_uri: param("redirect_uri"),
                challenge: param("code_challenge"),
                nonce: param("nonce"),
                account: account.into(),
            },
        );
        let mut callback = url::Url::parse(&param("redirect_uri")).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("code", &code)
            .append_pair("state", &param("state"));
        callback.to_string()
    }

    /// The callback address when the user refuses at the provider.
    pub fn identity_deny(&self, authorize_url: &str) -> String {
        let url = url::Url::parse(authorize_url).unwrap();
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.into_owned())
                .unwrap()
        };
        let mut callback = url::Url::parse(&param("redirect_uri")).unwrap();
        callback
            .query_pairs_mut()
            .append_pair("error", "access_denied")
            .append_pair("state", &param("state"));
        callback.to_string()
    }
}

fn identity_response(
    server: &FakeServer,
    request: &HttpRequest,
    path: &str,
    now_ms: u64,
) -> Result<HttpResponse, PlatformError> {
    let mut identity = server.identity.borrow_mut();
    if identity.unreachable {
        return Err(PlatformError::Network(
            "identity provider unreachable".into(),
        ));
    }
    if (request.method.as_str(), path) != ("POST", "/oauth/token") {
        return Ok(response(404, json!({})));
    }
    if let Some(status) = identity.fail_status {
        return Ok(response(status, json!({"error": "server_error"})));
    }
    let form: BTreeMap<String, String> = url::form_urlencoded::parse(&request.body)
        .into_owned()
        .collect();
    let field = |name: &str| form.get(name).cloned().unwrap_or_default();
    let grant = field("grant_type");
    identity.requests.push(grant.clone());
    let invalid = || Ok(response(400, json!({"error": "invalid_grant"})));
    let (account, nonce) = match grant.as_str() {
        "authorization_code" => {
            use base64::Engine;
            use sha2::Digest;
            let Some(issued) = identity.codes.remove(&field("code")) else {
                return invalid();
            };
            let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(sha2::Sha256::digest(field("code_verifier").as_bytes()));
            if issued.client_id != field("client_id")
                || issued.redirect_uri != field("redirect_uri")
                || issued.challenge != challenge
            {
                return invalid();
            }
            (issued.account, Some(issued.nonce))
        }
        "refresh_token" => {
            let Some(account) = identity
                .refresh_tokens
                .get(&field("refresh_token"))
                .cloned()
            else {
                return invalid();
            };
            if identity.revoked {
                return invalid();
            }
            (account, None)
        }
        _ => return Ok(response(400, json!({"error": "unsupported_grant_type"}))),
    };
    let now_s = now_ms / 1000;
    let lifetime = identity.lifetime_secs.unwrap_or(3600);
    let subject = identity
        .access_account_override
        .clone()
        .unwrap_or(account.clone());
    let mut body = json!({
        "access_token": jwt(json!({"sub": subject, "exp": now_s + lifetime})),
        "token_type": "Bearer",
        "expires_in": lifetime,
    });
    if grant == "authorization_code" || identity.rotate_refresh {
        identity.counter += 1;
        let token = format!("refresh-{}", identity.counter);
        identity
            .refresh_tokens
            .insert(token.clone(), account.clone());
        body["refresh_token"] = json!(token);
    }
    if let Some(nonce) = nonce {
        let mut claims = json!({
            "iss": identity.issuer_override.clone().unwrap_or_else(|| IDENTITY.into()),
            "aud": identity.audience_override.clone().unwrap_or_else(|| IDENTITY_CLIENT.into()),
            "sub": account,
            "nonce": identity.nonce_override.clone().unwrap_or(nonce),
            "exp": now_s + 3600,
        });
        if let Some(azp) = &identity.azp {
            claims["azp"] = json!(azp);
        }
        body["id_token"] = json!(jwt(claims));
    }
    Ok(response(200, body))
}

impl FakeServer {
    pub fn open_thread_streams(&self) -> usize {
        self.state.borrow().open_threads.values().sum()
    }
    pub fn thread_subscribes(&self, thread: &str) -> usize {
        self.state
            .borrow()
            .thread_subscribes
            .iter()
            .filter(|id| *id == thread)
            .count()
    }
    pub fn open_threads_of(&self, thread: &str) -> usize {
        self.state
            .borrow()
            .open_threads
            .get(thread)
            .copied()
            .unwrap_or(0)
    }
    /// Closes every connection from the server side.
    pub fn hang_up(&self) {
        for hangup in self.state.borrow_mut().hangups.drain(..) {
            let _ = hangup.unbounded_send(());
        }
    }
}

#[derive(Clone)]
pub struct TestPlatform {
    pub fake: FakePlatform,
    pub server: Rc<FakeServer>,
    /// The shell's cloud session, as a managed sign-in provides it: answers `CloudIdentity` and
    /// `CloudToken` in place of the fixture's signed-in flag.
    pub cloud_session: Rc<RefCell<Option<CloudSessionHook>>>,
}

pub type CloudSessionHook = Rc<dyn Fn(&HostAction) -> Option<HostFuture<'static, HostReply>>>;

pub struct Harness {
    pub pool: LocalPool,
    pub platform: TestPlatform,
}

impl Harness {
    pub fn new(environment: &str) -> Self {
        let pool = LocalPool::new();
        let server = Rc::new(FakeServer {
            environment: environment.into(),
            state: RefCell::default(),
            identity: RefCell::default(),
            spawner: pool.spawner(),
        });
        Self {
            pool,
            platform: TestPlatform {
                fake: FakePlatform::default(),
                server,
                cloud_session: Rc::default(),
            },
        }
    }
    pub fn server(&self) -> &FakeServer {
        &self.platform.server
    }
    /// A spawner for code that keeps futures running on the harness executor.
    pub fn spawner(&self) -> Rc<dyn Fn(LocalBoxFuture<'static, ()>)> {
        let spawner = self.pool.spawner();
        Rc::new(move |future| spawner.spawn_local(future).unwrap())
    }
    pub fn spawn(&self, future: impl std::future::Future<Output = ()> + 'static) {
        self.pool.spawner().spawn_local(future).unwrap();
    }
    /// Runs every task until all of them wait on something.
    pub fn settle(&mut self) {
        self.pool.run_until_stalled();
    }
    /// Runs `future` to completion, settling other tasks around it.
    pub fn run<T: 'static>(&mut self, future: impl std::future::Future<Output = T> + 'static) -> T {
        let slot = Rc::new(RefCell::new(None));
        let output = slot.clone();
        self.spawn(async move {
            *output.borrow_mut() = Some(future.await);
        });
        self.settle();
        slot.borrow_mut().take().expect("future did not finish")
    }
    /// Advances the manual clock in steps, settling after each.
    pub fn advance(&mut self, milliseconds: u64) {
        for _ in 0..milliseconds / 250 {
            self.platform.fake.advance(250);
            self.settle();
        }
    }
}

fn response(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        headers: Default::default(),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

pub fn descriptor(environment: &str) -> Value {
    json!({"environmentId":environment,"label":"Fake host","platform":{"os":"linux","arch":"x64"},"serverVersion":"1.0.0","capabilities":{"terminal":true,"desktopIntegration":false},"orchestrationProtocolVersion":t3_contracts::environment::ORCHESTRATION_PROTOCOL_VERSION})
}

pub fn config(environment: &str) -> Value {
    let mut config: Value = serde_json::from_str(
        include_str!("../../../../fixtures/samples/ServerConfig.jsonl")
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    config["environment"]["environmentId"] = json!(environment);
    config["environment"]["label"] = json!("Fake host");
    config["environment"]["capabilities"]["commandOutputStreaming"] = json!(true);
    config
}

struct OpenCommandOutput {
    server: Weak<FakeServer>,
}

impl Drop for OpenCommandOutput {
    fn drop(&mut self) {
        if let Some(server) = self.server.upgrade() {
            server.state.borrow_mut().command_outputs_open -= 1;
        }
    }
}

pub fn thread_json(id: &str) -> Value {
    json!({"id":id,"projectId":"project","title":"Thread","providerInstanceId":"codex","modelSelection":{"instanceId":"codex","model":"gpt-5.4"},"runtimeMode":"full-access","interactionMode":"default","branch":null,"worktreePath":null,"activeProviderThreadId":null,"lineage":{"rootThreadId":id,"parentThreadId":null,"relationshipToParent":null},"forkedFrom":null,"createdBy":"user","creationSource":"web","createdAt":NOW,"updatedAt":NOW,"archivedAt":null,"settledOverride":null,"settledAt":null,"lastVisitedAt":null,"deletedAt":null})
}

pub fn shell_snapshot(threads: &[&str]) -> Value {
    let threads: Vec<Value> = threads
        .iter()
        .map(|id| {
            let mut thread = thread_json(id);
            thread.as_object_mut().unwrap().extend(json!({"latestRunId":null,"activeRunId":null,"status":"idle","pendingRuntimeRequest":null,"latestVisibleMessage":null,"latestUserMessageAt":null,"hasActionableProposedPlan":false,"itemCount":1,"visibleItemCount":1}).as_object().unwrap().clone());
            thread
        })
        .collect();
    json!({"schemaVersion":1,"snapshotSequence":1,"threads":threads,"archivedThreads":[],"projects":[{"id":"project","title":"Project","workspaceRoot":"/workspace/project","repositoryIdentity":null,"defaultModelSelection":null,"scripts":[],"createdAt":NOW,"updatedAt":NOW}]})
}

pub fn thread_snapshot(id: &str) -> Value {
    let item = json!({"id":format!("{id}-item"),"type":"command_execution","threadId":id,"runId":null,"nodeId":null,"providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,"status":"completed","title":"Command","input":"pwd","output":"done","exitCode":0,"startedAt":NOW,"completedAt":NOW,"updatedAt":NOW});
    json!({"kind":"snapshot","snapshotSequence":1,"projection":{"thread":thread_json(id),"runs":[],"attempts":[],"nodes":[],"subagents":[],"providerSessions":[],"providerThreads":[],"providerTurns":[],"runtimeRequests":[],"messages":[],"plans":[],"turnItems":[item.clone()],"checkpointScopes":[],"checkpoints":[],"contextHandoffs":[],"contextTransfers":[],"visibleTurnItems":[{"position":0,"visibility":"local","sourceThreadId":id,"sourceItemId":item["id"],"item":item}],"updatedAt":NOW}})
}

impl Storage for TestPlatform {
    fn get(&self, area: StorageArea, key: StorageKey) -> HostFuture<'_, Option<Vec<u8>>> {
        let damaged = {
            let state = self.server.state.borrow();
            state.undecryptable.as_deref() == Some(key.namespace.as_str())
                && state
                    .undecryptable_record
                    .as_deref()
                    .is_none_or(|record| key.record.contains(record))
        };
        if area == StorageArea::Secure && damaged {
            return async { Err(PlatformError::Storage("authentication tag mismatch".into())) }
                .boxed_local();
        }
        self.fake.get(area, key)
    }
    fn write(&self, area: StorageArea, writes: Vec<StorageWrite>) -> HostFuture<'_, ()> {
        if area == StorageArea::Secure
            && let Some(hold) = self.server.state.borrow_mut().hold_secure_write.take()
        {
            let mut held = HeldWrite(self.server.clone(), Some(DetachedWrite::Write(writes)));
            let fake = self.fake.clone();
            return async move {
                let _ = hold.await;
                let Some(DetachedWrite::Write(writes)) = held.1.take() else {
                    unreachable!("a held write is landed once");
                };
                fake.write(area, writes).await
            }
            .boxed_local();
        }
        if self.server.state.borrow().fail_device_preference_write
            && writes
                .iter()
                .any(|write| write.key.namespace == "ui-preference")
        {
            return async { Err(PlatformError::Storage("fixture disk full".into())) }.boxed_local();
        }
        self.fake.write(area, writes)
    }
    fn list(&self, area: StorageArea, namespace: String) -> HostFuture<'_, Vec<StorageKey>> {
        self.fake.list(area, namespace)
    }
    fn transaction(&self, transaction: StorageTransaction) -> HostFuture<'_, bool> {
        if self.server.state.borrow().refuse_catalog_save
            && transaction
                .ordinary
                .iter()
                .any(|w| w.key.namespace == "connection-catalog")
        {
            return async { Err(PlatformError::Storage("catalog save refused".into())) }
                .boxed_local();
        }
        if !transaction.secure.is_empty()
            && let Some(hold) = self.server.state.borrow_mut().hold_secure_write.take()
        {
            let mut held = HeldWrite(
                self.server.clone(),
                Some(DetachedWrite::Transaction(transaction)),
            );
            let fake = self.fake.clone();
            return async move {
                let _ = hold.await;
                let Some(DetachedWrite::Transaction(transaction)) = held.1.take() else {
                    unreachable!("a held write is landed once");
                };
                fake.transaction(transaction).await
            }
            .boxed_local();
        }
        self.fake.transaction(transaction)
    }
}

impl TestPlatform {
    fn host_account(&self) -> String {
        self.server
            .state
            .borrow()
            .host_account
            .clone()
            .unwrap_or_else(|| ACCOUNT.to_owned())
    }
}

impl Platform for TestPlatform {
    // The desktop host: it also serves the SSH actions, and opens editor deep links.
    fn external_url_surface(&self) -> t3_client::persistence::external_links::ExternalUrlSurface {
        t3_client::persistence::external_links::ExternalUrlSurface::Desktop
    }
    fn now_epoch_ms(&self) -> u64 {
        self.fake.now_epoch_ms()
    }
    fn monotonic_ms(&self) -> u64 {
        self.fake.monotonic_ms()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, PlatformError> {
        if self.server.state.borrow().fail_random {
            return Err(PlatformError::Unsupported("random source".into()));
        }
        self.fake.random_bytes(length)
    }
    fn sleep(&self, milliseconds: u64) -> LocalBoxFuture<'_, ()> {
        self.fake.sleep(milliseconds)
    }
    fn yield_to_host(&self) -> LocalBoxFuture<'_, ()> {
        self.fake.yield_to_host()
    }
    fn events(&self) -> LocalBoxStream<'static, PlatformEvent> {
        self.fake.events()
    }
    fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        let server = self.server.clone();
        let now_ms = self.fake.now_epoch_ms();
        async move {
            let url = url::Url::parse(&request.url).unwrap();
            let path = url.path().to_owned();
            if url.host_str() == Some("relay.test") {
                return Ok(relay_response(&server, &request, &path));
            }
            if url.host_str() == Some("identity.test") {
                let hold = server.identity.borrow_mut().hold_token_request.take();
                if let Some(hold) = hold {
                    let _ = hold.await;
                }
                return identity_response(&server, &request, &path, now_ms);
            }
            server.state.borrow_mut().http.push(path.clone());
            let host = url.host_str().unwrap_or_default().to_owned();
            server.state.borrow_mut().environment_requests.push((host, path.clone()));
            if server.state.borrow().unreachable {
                return Err(PlatformError::Network("host unreachable".into()));
            }
            let environment = server.environment.clone();
            Ok(match (request.method.as_str(), path.as_str()) {
                ("GET", "/.well-known/t3/environment") => {
                    let mut descriptor = descriptor(&environment);
                    if server.state.borrow().outdated {
                        descriptor["orchestrationProtocolVersion"] =
                            json!(t3_contracts::environment::ORCHESTRATION_PROTOCOL_VERSION - 1);
                        descriptor["capabilities"]["serverSelfUpdate"] = json!("respawn");
                    }
                    response(200, descriptor)
                }
                ("GET", "/api/auth/session") => response(
                    200,
                    json!({"authenticated":true,"auth":{"policy":"remote-reachable","bootstrapMethods":[],"sessionMethods":[],"sessionCookieName":"session"},"permissions":server.state.borrow().permissions.clone().unwrap_or_else(|| vec!["orchestration:read".into(),"orchestration:operate".into()])}),
                ),
                ("POST", "/api/auth/websocket-ticket" | "/api/auth/websocket-ticket/rpc") => {
                    response(200, json!({"ticket":"ticket","expiresAt":"2036-01-01T00:00:00.000Z"}))
                }
                ("POST", "/oauth/token") => response(
                    200,
                    json!({"access_token":"paired-bearer","issued_token_type":"urn:ietf:params:oauth:token-type:access_token","token_type": if request.headers.keys().any(|name| name.eq_ignore_ascii_case("dpop")) { "DPoP" } else { "Bearer" },"expires_in":3600,"scope":"orchestration:read orchestration:operate"}),
                ),
                ("GET", "/test-assets/rewind-note") => HttpResponse {
                    status: 200,
                    headers: Default::default(),
                    body: b"note".to_vec(),
                },
                // Snapshots come over the socket; HTTP answers that it cannot serve them.
                _ => response(503, json!({})),
            })
        }
        .boxed_local()
    }
    fn websocket(&self, _request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        let server = self.server.clone();
        async move {
            let refused = {
                let state = server.state.borrow();
                state.unreachable || state.refuse_sockets
            };
            if refused {
                return Err(PlatformError::Network("websocket upgrade refused".into()));
            }
            let (to_server, server_incoming) = mpsc::unbounded::<Frame>();
            let (server_outgoing, from_server) = mpsc::unbounded::<Frame>();
            let (hangup, hung_up) = mpsc::unbounded();
            {
                let mut state = server.state.borrow_mut();
                state.sockets_opened += 1;
                state.sockets_open += 1;
                state.hangups.push(hangup);
            }
            let handler = FakeHandler {
                server: Rc::downgrade(&server),
            };
            let weak = Rc::downgrade(&server);
            let extra_methods = server.state.borrow().extra_methods.clone();
            let serve = async move {
                let mut rpc = t3_rpc::AsyncServer::new(
                    server_outgoing.sink_map_err(|error| error.to_string()),
                    server_incoming.map(Ok::<Frame, String>),
                    handler,
                );
                {
                    use t3_contracts::rpc::*;
                    use t3_rpc::CallKind::{Stream, Unary};
                    for (tag, kind) in [
                        (tag::<WsServerGetConfigRpc>(), Unary),
                        (tag::<WsServerProbeRpc>(), Unary),
                        (tag::<WsServerUpdateSettingsRpc>(), Unary),
                        (tag::<WsServerRefreshProvidersRpc>(), Unary),
                        (tag::<WsSubscribeServerConfigRpc>(), Stream),
                        (tag::<WsOrchestrationV2SubscribeShellRpc>(), Stream),
                        (tag::<WsOrchestrationV2SubscribeThreadRpc>(), Stream),
                        (tag::<WsOrchestrationV2GetTurnDiffRpc>(), Unary),
                        (tag::<WsOrchestrationV2DispatchCommandRpc>(), Unary),
                        (tag::<WsProjectsWriteFileRpc>(), Unary),
                        (tag::<WsProjectsMutateRpc>(), Unary),
                        (tag::<WsFilesystemGetMetadataRpc>(), Unary),
                        (tag::<WsOrchestrationV2SubscribeCommandOutputRpc>(), Stream),
                    ] {
                        rpc.state.register(tag, kind);
                    }
                }
                for (tag, kind) in extra_methods {
                    rpc.state.register(tag, kind);
                }
                let run = rpc.run().fuse();
                let mut hung_up = hung_up.into_future().fuse();
                futures::pin_mut!(run);
                futures::select! {
                    _ = run => {},
                    _ = hung_up => {},
                }
                if let Some(server) = weak.upgrade() {
                    server.state.borrow_mut().sockets_open -= 1;
                }
            };
            server.spawner.spawn_local(serve).unwrap();
            Ok(Box::new(Socket {
                to_server: Some(to_server),
                from_server,
                closing: server.state.borrow().hold_socket_close,
                server: Rc::downgrade(&self.server),
            }) as Box<dyn WebSocket>)
        }
        .boxed_local()
    }
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        let hook = self.cloud_session.borrow().clone();
        if let Some(answer) = hook.and_then(|hook| hook(&action)) {
            return answer;
        }
        let reply = |reply: HostReply| async move { Ok(reply) }.boxed_local();
        let signed_in = self.server.state.borrow().signed_in;
        let (jwk, thumbprint) = dpop_key();
        let ssh = |kind: &str, alias: &str| {
            self.server
                .state
                .borrow_mut()
                .ssh
                .push(format!("{kind} {alias}"));
        };
        match action {
            // Every client presents itself when pairing, as the TypeScript clients do.
            HostAction::ClientPresentation if !self.server.state.borrow().anonymous => {
                reply(HostReply::Document(json!({"label":"Test client"})))
            }
            HostAction::CloudIdentity | HostAction::CloudToken
                if self.server.state.borrow().host_session_fails =>
            {
                async {
                    Err(t3_client::platform::PlatformError::Network(
                        "host session failed".into(),
                    ))
                }
                .boxed_local()
            }
            HostAction::CloudIdentity => {
                let account = self.host_account();
                reply(HostReply::Text(signed_in.then_some(account)))
            }
            HostAction::CloudToken => {
                let account = self.host_account();
                reply(HostReply::Text(signed_in.then(|| cloud_token(&account))))
            }
            HostAction::RelayDeviceId => reply(HostReply::Text(Some("device-1".into()))),
            HostAction::DpopPublicJwk => reply(HostReply::Document(jwk)),
            HostAction::DpopThumbprint => reply(HostReply::Text(Some(thumbprint))),
            HostAction::DpopSign { .. } => reply(HostReply::Bytes(vec![3; 64])),
            HostAction::SshProvision { target, .. } => {
                ssh("provision", &target.alias);
                reply(HostReply::Document(
                    json!({"environmentId": self.server.environment, "label": "", "bootstrap": ssh_bootstrap(&target.alias), "bearerToken": "ssh-bearer"}),
                ))
            }
            HostAction::SshPrepare { target, .. } => {
                ssh("prepare", &target.alias);
                reply(HostReply::Document(
                    json!({"bootstrap": ssh_bootstrap(&target.alias), "bearerToken": "ssh-bearer"}),
                ))
            }
            HostAction::SshDisconnect(target) => {
                ssh("disconnect", &target.alias);
                reply(HostReply::Unit)
            }
            action => self.fake.host(action),
        }
    }
}

struct Socket {
    to_server: Option<mpsc::UnboundedSender<Frame>>,
    from_server: mpsc::UnboundedReceiver<Frame>,
    closing: bool,
    server: Weak<FakeServer>,
}

impl WebSocket for Socket {
    fn send(&mut self, frame: Frame) -> HostFuture<'_, ()> {
        async move {
            self.to_server
                .as_ref()
                .ok_or(PlatformError::Closed)?
                .unbounded_send(frame)
                .map_err(|_| PlatformError::Closed)
        }
        .boxed_local()
    }
    fn receive(&mut self) -> HostFuture<'_, Option<Frame>> {
        async move { Ok(self.from_server.next().await) }.boxed_local()
    }
    fn close(&mut self) -> HostFuture<'_, ()> {
        async move {
            if let Some(server) = self.server.upgrade() {
                server.state.borrow_mut().socket_closes += 1;
            }
            self.to_server = None;
            if self.closing {
                futures::future::pending::<()>().await;
            }
            Ok(())
        }
        .boxed_local()
    }
}

/// Counts a `subscribeThread` stream as open until the server drops it.
struct OpenThread {
    server: Weak<FakeServer>,
    thread: String,
}

impl Drop for OpenThread {
    fn drop(&mut self) {
        if let Some(server) = self.server.upgrade() {
            let mut state = server.state.borrow_mut();
            if let Some(count) = state.open_threads.get_mut(&self.thread) {
                *count -= 1;
                if *count == 0 {
                    state.open_threads.remove(&self.thread);
                }
            }
        }
    }
}

struct FakeHandler {
    server: Weak<FakeServer>,
}

fn tag<M: RpcMethod>() -> &'static str {
    M::TAG
}

/// Answers `items`, then stays open; dropping the stream drops `guard`.
fn live<G: 'static>(items: Vec<Value>, guard: G) -> HandlerOutput {
    HandlerOutput::Stream(
        futures::stream::once(async move { Ok(items) })
            .chain(futures::stream::pending())
            .map(move |item| {
                let _ = &guard;
                item
            })
            .boxed_local(),
    )
}

impl Handler for FakeHandler {
    fn handle(&mut self, request: Request) -> HandlerOutput {
        use t3_contracts::rpc::*;
        let Some(server) = self.server.upgrade() else {
            return HandlerOutput::Unary(async { Exit::die("server gone") }.boxed_local());
        };
        let environment = server.environment.clone();
        let tag = request.tag.as_str();
        let extra = server.state.borrow().extra_rpc.clone();
        if let Some(output) = extra.and_then(|extra| extra(&request)) {
            return output;
        }
        let scripted = {
            let mut state = server.state.borrow_mut();
            state
                .rpc_calls
                .push((tag.to_owned(), request.payload.clone()));
            state
                .rpc_script
                .get_mut(tag)
                .and_then(|script| script.pop_front())
        };
        if let Some(answer) = scripted {
            return HandlerOutput::Unary(
                async move {
                    match answer {
                        Ok(value) => Exit::success(value),
                        Err(error) => Exit::fail(error),
                    }
                }
                .boxed_local(),
            );
        }
        if tag == self::tag::<WsServerGetConfigRpc>() {
            let config = config(&environment);
            HandlerOutput::Unary(async move { Exit::success(config) }.boxed_local())
        } else if tag == self::tag::<WsServerProbeRpc>() {
            HandlerOutput::Unary(async { Exit::success(json!({})) }.boxed_local())
        } else if tag == self::tag::<WsSubscribeServerConfigRpc>() {
            let mut config = config(&environment);
            if let Some(endpoints) = server.state.borrow().direct_endpoints.clone() {
                config["directEndpoints"] = endpoints;
            }
            live(
                vec![json!({"version":1,"type":"snapshot","config":config})],
                (),
            )
        } else if tag == self::tag::<WsOrchestrationV2SubscribeShellRpc>() {
            server.state.borrow_mut().shell_subscribes += 1;
            live(
                vec![
                    json!({"kind":"snapshot","snapshot":shell_snapshot(&["t1", "t2"])}),
                    json!({"kind":"synchronized"}),
                ],
                (),
            )
        } else if tag == self::tag::<WsOrchestrationV2DispatchCommandRpc>()
            && self
                .server
                .upgrade()
                .is_some_and(|server| server.state.borrow().hold_dispatches)
        {
            HandlerOutput::Unary(futures::future::pending().boxed_local())
        } else if tag == self::tag::<WsOrchestrationV2DispatchCommandRpc>() {
            // The Rust server's refusal seen 2026-11-14 when no provider adapter is registered.
            let refusal = json!({"_tag":"OrchestrationV2DispatchCommandError","commandId":request.payload["commandId"],"commandType":request.payload["type"],"message":"Failed to dispatch orchestration V2 command","detail":"service ProviderAdapterRegistry.get: No orchestration provider adapter is registered for codex."});
            HandlerOutput::Unary(async move { Exit::fail(refusal) }.boxed_local())
        } else if tag == self::tag::<WsOrchestrationV2GetTurnDiffRpc>() {
            server.state.borrow_mut().turn_diffs += 1;
            let mut answer = request.payload.clone();
            answer["diff"] = json!("diff --git a/x b/x");
            if let Some(object) = answer.as_object_mut() {
                object.remove("ignoreWhitespace");
            }
            HandlerOutput::Unary(async move { Exit::success(answer) }.boxed_local())
        } else if tag == self::tag::<WsOrchestrationV2SubscribeCommandOutputRpc>() {
            let (running, snapshot) = {
                let mut state = server.state.borrow_mut();
                state.command_output_subscribes += 1;
                state.command_outputs_open += 1;
                (state.command_running, state.command_snapshot.clone())
            };
            let snapshot = snapshot.as_deref().unwrap_or("install\n12%");
            let mut frames =
                vec![json!({"kind":"replace","text":snapshot,"truncated":false,"running":true})];
            if !running {
                frames.push(
                    json!({"kind":"append","text":"\r100%\n","truncated":false,"running":false}),
                );
            }
            live(
                frames,
                OpenCommandOutput {
                    server: self.server.clone(),
                },
            )
        } else if tag == self::tag::<WsOrchestrationV2SubscribeThreadRpc>() {
            let thread = request.payload["threadId"].as_str().unwrap().to_owned();
            {
                let mut state = server.state.borrow_mut();
                state.thread_subscribes.push(thread.clone());
                *state.open_threads.entry(thread.clone()).or_default() += 1;
            }
            let guard = OpenThread {
                server: self.server.clone(),
                thread: thread.clone(),
            };
            let items = vec![
                server
                    .state
                    .borrow()
                    .thread_snapshots
                    .get(&thread)
                    .cloned()
                    .unwrap_or_else(|| thread_snapshot(&thread)),
                json!({"kind":"synchronized"}),
            ];
            let updates = server.state.borrow_mut().thread_updates.remove(&thread);
            if let Some(updates) = updates {
                HandlerOutput::Stream(
                    futures::stream::once(async move { Ok(items) })
                        .chain(updates.map(Ok))
                        .map(move |item| {
                            let _ = &guard;
                            item
                        })
                        .boxed_local(),
                )
            } else if server.state.borrow().thread_streams_end {
                HandlerOutput::Stream(
                    futures::stream::once(async move {
                        let _ = &guard;
                        Ok(items)
                    })
                    .boxed_local(),
                )
            } else {
                live(items, guard)
            }
        } else {
            let tag = tag.to_owned();
            eprintln!("fake server: unscripted {tag} {}", request.payload);
            HandlerOutput::Unary(
                async move { Exit::die(format!("unscripted {tag}")) }.boxed_local(),
            )
        }
    }
}

pub fn environment(id: &str) -> EnvironmentId {
    EnvironmentId(id.into())
}

pub fn thread(id: &str) -> ThreadId {
    ThreadId(id.into())
}
