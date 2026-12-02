use crate::{
    environment::Platform,
    sensitive::{SecretString, Sensitive, ServiceError},
    transport::{HttpRequest, HttpTransport, ProviderClock},
};
use serde_json::{Value, json};
use std::{
    any::Any,
    collections::BTreeMap,
    future::Future,
    path::Path,
    sync::{
        Arc, LazyLock, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use t3_contracts::provider_usage_limits::{
    ProviderConsumeResetCreditOutcome as Outcome, ServerProviderResetCredits,
};
use tokio::sync::{Mutex, Notify, watch};

const MAX_RESET_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_RESET_JSON_DEPTH: usize = 32;
const MAX_RESET_JSON_NODES: usize = 50_000;
const MAX_GRANTS: usize = 256;
const MAX_CLEARS: usize = 64;
const MAX_ORG_LEN: usize = 128;
const DEFAULT_REDEEM_TIMEOUT: Duration = Duration::from_secs(90);

type FlightResult = Result<Outcome, Arc<dyn Any + Send + Sync>>;
struct ActiveFlight {
    id: u64,
    rx: watch::Receiver<Option<FlightResult>>,
    waiters: usize,
    started: bool,
    no_waiters: Arc<Notify>,
}
struct WaiterGuard {
    slot: Arc<AccountSlot>,
    credit_key: String,
    flight_id: u64,
}
impl Drop for WaiterGuard {
    fn drop(&mut self) {
        let notify = {
            let mut active = self
                .slot
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(flight) = active.get_mut(&self.credit_key)
                && flight.id == self.flight_id
            {
                flight.waiters = flight.waiters.saturating_sub(1);
                if flight.waiters == 0 && !flight.started {
                    // Atomically evict the unstarted flight when its last caller leaves so a
                    // concurrent repress starts a fresh flight instead of joining a dying one.
                    active.remove(&self.credit_key).map(|f| f.no_waiters)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(no_waiters) = notify {
            no_waiters.notify_waiters();
        }
    }
}
struct AccountSlot {
    /// Serializes distinct credit redemptions for the same account so they never interleave.
    serial: Arc<Mutex<()>>,
    /// Per-credit idempotency key retained across unsettled failures, timeouts, and panics.
    pending: Arc<Mutex<BTreeMap<String, String>>>,
    /// Active server-owned redemptions keyed by credit identifier.
    in_flight: StdMutex<BTreeMap<String, ActiveFlight>>,
    next_flight_id: AtomicU64,
}
impl Default for AccountSlot {
    fn default() -> Self {
        Self {
            serial: Arc::new(Mutex::new(())),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            in_flight: StdMutex::new(BTreeMap::new()),
            next_flight_id: AtomicU64::new(1),
        }
    }
}
impl AccountSlot {
    fn is_flight_live(&self, credit_key: &str, flight_id: u64) -> bool {
        let active = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active
            .get(credit_key)
            .is_some_and(|flight| flight.id == flight_id && flight.waiters > 0)
    }
    fn commit_flight_start(&self, credit_key: &str, flight_id: u64, shutdown: &AtomicBool) -> bool {
        let mut active = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if shutdown.load(Ordering::SeqCst) {
            return false;
        }
        let Some(flight) = active.get_mut(credit_key) else {
            return false;
        };
        if flight.id != flight_id || flight.waiters == 0 {
            return false;
        }
        flight.started = true;
        true
    }
}
struct FlightGuard {
    slot: Arc<AccountSlot>,
    credit_key: String,
    flight_id: u64,
    tx: Option<watch::Sender<Option<FlightResult>>>,
}
impl FlightGuard {
    fn remove_if_owned(&self) {
        let mut active = self
            .slot
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active
            .get(&self.credit_key)
            .is_some_and(|flight| flight.id == self.flight_id)
        {
            active.remove(&self.credit_key);
        }
    }
    fn finish(mut self, result: FlightResult) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
        self.remove_if_owned();
    }
}
impl Drop for FlightGuard {
    fn drop(&mut self) {
        if self.tx.take().is_some() {
            self.remove_if_owned();
        }
    }
}

#[derive(Default)]
pub struct ResetCreditCoordinator {
    accounts: Mutex<BTreeMap<String, Arc<AccountSlot>>>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    tasks: StdMutex<Vec<tokio::task::JoinHandle<()>>>,
}
impl ResetCreditCoordinator {
    pub fn shared() -> Arc<Self> {
        static SHARED: LazyLock<Arc<ResetCreditCoordinator>> =
            LazyLock::new(|| Arc::new(ResetCreditCoordinator::default()));
        SHARED.clone()
    }
    /// Stops accepting new redemptions, cancels queued unsent redemptions immediately, and waits
    /// up to `grace` for in-flight redemptions to finish before aborting and joining any stragglers.
    pub async fn shutdown(&self, grace: Duration) {
        let mut handles = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.shutdown.store(true, Ordering::SeqCst);
            std::mem::take(&mut *tasks)
        };
        self.shutdown_notify.notify_waiters();
        let deadline = tokio::time::Instant::now() + grace;
        for handle in &mut handles {
            if handle.is_finished() {
                continue;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() || tokio::time::timeout(remaining, &mut *handle).await.is_err() {
                handle.abort();
                let _ = handle.await;
            }
        }
    }
    pub async fn redeem<E, F, Fut>(
        &self,
        account: &str,
        credit_key: &str,
        consume: F,
        settled: impl Fn(&E) -> bool + Send + Sync + 'static,
        aborted_error: E,
    ) -> Result<Outcome, E>
    where
        E: Clone + Send + Sync + 'static,
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Outcome, E>> + Send + 'static,
    {
        self.redeem_with_timeout(
            account,
            credit_key,
            DEFAULT_REDEEM_TIMEOUT,
            consume,
            settled,
            |outcome| async move { Ok(outcome) },
            aborted_error,
        )
        .await
    }
    /// Runs a server-owned redemption that stays cancellable while queued behind another credit
    /// on the same account, and detaches once the upstream `consume` request starts.
    ///
    /// Concurrent callers for the same `(account, credit_key)` await the running task and never
    /// take over or send a second upstream request. Callers for a different `credit_key` on the
    /// same account queue behind the account's serialization lock and run sequentially; if all
    /// callers for a queued credit leave before its upstream request begins, it is skipped with
    /// zero upstream calls.
    pub async fn redeem_with_refresh<E, F, Fut, A, AFut>(
        &self,
        account: &str,
        credit_key: &str,
        consume: F,
        settled: impl Fn(&E) -> bool + Send + Sync + 'static,
        after: A,
        aborted_error: E,
    ) -> Result<Outcome, E>
    where
        E: Clone + Send + Sync + 'static,
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Outcome, E>> + Send + 'static,
        A: FnOnce(Outcome) -> AFut + Send + 'static,
        AFut: Future<Output = Result<Outcome, E>> + Send + 'static,
    {
        self.redeem_with_timeout(
            account,
            credit_key,
            DEFAULT_REDEEM_TIMEOUT,
            consume,
            settled,
            after,
            aborted_error,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn redeem_with_timeout<E, F, Fut, A, AFut>(
        &self,
        account: &str,
        credit_key: &str,
        timeout: Duration,
        consume: F,
        settled: impl Fn(&E) -> bool + Send + Sync + 'static,
        after: A,
        aborted_error: E,
    ) -> Result<Outcome, E>
    where
        E: Clone + Send + Sync + 'static,
        F: FnOnce(String) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Outcome, E>> + Send + 'static,
        A: FnOnce(Outcome) -> AFut + Send + 'static,
        AFut: Future<Output = Result<Outcome, E>> + Send + 'static,
    {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(aborted_error);
        }
        let slot = self
            .accounts
            .lock()
            .await
            .entry(account.into())
            .or_default()
            .clone();
        let credit_key_owned = credit_key.to_owned();
        // A caller-supplied Clone can panic. Run it before the flight guard can
        // unwind and try to take the in-flight lock again.
        let task_aborted = aborted_error.clone();
        let (is_leader, mut rx, _waiter) = {
            let mut active = slot
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(flight) = active.get_mut(&credit_key_owned) {
                flight.waiters += 1;
                let waiter = WaiterGuard {
                    slot: slot.clone(),
                    credit_key: credit_key_owned.clone(),
                    flight_id: flight.id,
                };
                (false, flight.rx.clone(), waiter)
            } else {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.shutdown.load(Ordering::SeqCst) {
                    return Err(aborted_error);
                }
                let flight_id = slot.next_flight_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                let no_waiters = Arc::new(Notify::new());
                active.insert(
                    credit_key_owned.clone(),
                    ActiveFlight {
                        id: flight_id,
                        rx: rx.clone(),
                        waiters: 1,
                        started: false,
                        no_waiters: no_waiters.clone(),
                    },
                );
                let waiter = WaiterGuard {
                    slot: slot.clone(),
                    credit_key: credit_key_owned.clone(),
                    flight_id,
                };
                let guard = FlightGuard {
                    slot: slot.clone(),
                    credit_key: credit_key_owned.clone(),
                    flight_id,
                    tx: Some(tx),
                };
                let task_slot = slot.clone();
                let task_credit_key = credit_key_owned.clone();
                let task_shutdown = self.shutdown.clone();
                let task_shutdown_notify = self.shutdown_notify.clone();
                let handle = tokio::spawn(async move {
                    let _serial = loop {
                        let shutdown_notified = task_shutdown_notify.notified();
                        tokio::pin!(shutdown_notified);
                        shutdown_notified.as_mut().enable();
                        let no_waiters_notified = no_waiters.notified();
                        tokio::pin!(no_waiters_notified);
                        no_waiters_notified.as_mut().enable();
                        if task_shutdown.load(Ordering::SeqCst)
                            || !task_slot.is_flight_live(&task_credit_key, flight_id)
                        {
                            guard.finish(Err(Arc::new(task_aborted) as Arc<dyn Any + Send + Sync>));
                            return;
                        }
                        tokio::select! {
                            biased;
                            _ = &mut shutdown_notified => {
                                guard.finish(Err(Arc::new(task_aborted) as Arc<dyn Any + Send + Sync>));
                                return;
                            }
                            _ = &mut no_waiters_notified => {
                                if !task_slot.is_flight_live(&task_credit_key, flight_id) {
                                    guard.finish(Err(Arc::new(task_aborted) as Arc<dyn Any + Send + Sync>));
                                    return;
                                }
                            }
                            serial = task_slot.serial.lock() => break serial,
                        }
                    };
                    // Atomically commit to starting the upstream POST under `in_flight` lock;
                    // once committed, caller drops will no longer evict this flight.
                    if !task_slot.commit_flight_start(&task_credit_key, flight_id, &task_shutdown) {
                        guard.finish(Err(Arc::new(task_aborted) as Arc<dyn Any + Send + Sync>));
                        return;
                    }
                    let key = {
                        let mut pending = task_slot.pending.lock().await;
                        pending
                            .entry(task_credit_key.clone())
                            .or_insert_with(|| uuid::Uuid::new_v4().to_string())
                            .clone()
                    };
                    // Time-box ONLY the upstream consume request. Post-reset refresh runs under its
                    // own deadline so a slow refresh never turns a spent credit into a failed POST.
                    let consumed = match tokio::time::timeout(timeout, consume(key)).await {
                        Ok(result) => {
                            if result.as_ref().err().is_none_or(&settled) {
                                task_slot.pending.lock().await.remove(&task_credit_key);
                            }
                            result
                        }
                        Err(_) => Err(task_aborted),
                    };
                    let result = match consumed {
                        Ok(outcome) => after(outcome).await,
                        Err(error) => Err(error),
                    };
                    let shared = match &result {
                        Ok(outcome) => Ok(outcome.clone()),
                        Err(error) => Err(Arc::new(error.clone()) as Arc<dyn Any + Send + Sync>),
                    };
                    guard.finish(shared);
                });
                tasks.retain(|h| !h.is_finished());
                tasks.push(handle);
                (true, rx, waiter)
            }
        };
        let Ok(value) = rx.wait_for(Option::is_some).await else {
            return Err(aborted_error);
        };
        match value.clone() {
            Some(Ok(Outcome::Reset)) if !is_leader => Ok(Outcome::AlreadyRedeemed),
            Some(Ok(outcome)) => Ok(outcome),
            Some(Err(error)) => error
                .downcast_ref::<E>()
                .cloned()
                .map_or(Err(aborted_error), Err),
            None => Err(aborted_error),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ClaudeResetError {
    #[error("Claude returned a malformed reset credit.")]
    MalformedCredit,
    #[error("Claude could not read its login.")]
    LoginUnreadable,
    #[error("Claude could not read its account.")]
    AccountUnreadable,
    #[error("Sign in to Claude again to redeem resets.")]
    SignedOut,
    #[error("Claude is rate limiting resets. Try again soon.")]
    RateLimited,
    #[error("Claude resets are cooling down. Try again later.")]
    CoolingDown,
    #[error("Claude could not confirm the reset. If you are still limited in a moment, try again.")]
    Unconfirmed,
    #[error("Claude could not redeem the reset.")]
    RequestFailed,
}
impl ClaudeResetError {
    pub fn settled(&self) -> bool {
        !matches!(self, Self::Unconfirmed | Self::RequestFailed)
    }
}
static GRANT: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[a-z0-9_-]{1,40}$").expect("grant ID"));
static REQUEST: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("request ID"));
static TIMESTAMP: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$")
        .expect("complete timestamp")
});
fn expiry(grant: &Value) -> Option<String> {
    let raw = grant["ends_at"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(|d| {
        d.to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    })
}
fn kind(grant: &Value) -> &'static str {
    if grant["gives_back_weekly"] == true {
        return "fable";
    }
    match grant["type"].as_str() {
        Some("session") => return "session",
        Some("weekly") => return "weekly",
        Some("full") => return "full",
        _ => {}
    }
    let limits = grant["clears"].as_array();
    let session = limits.is_some_and(|a| a.contains(&json!("five_hour")));
    let other = limits.is_some_and(|a| a.iter().any(|v| v != "five_hour"));
    match (session, other) {
        (true, false) => "session",
        (false, true) => "weekly",
        _ => "full",
    }
}
fn bounded_json(bytes: &[u8]) -> Option<Value> {
    if bytes.is_empty() || bytes.len() > MAX_RESET_RESPONSE_BYTES {
        return None;
    }
    let mut depth = 0usize;
    let mut nodes = 0usize;
    let mut in_string = false;
    let mut escape = false;
    for &byte in bytes {
        if in_string {
            if escape {
                escape = false;
            } else if byte == b'\\' {
                escape = true;
            } else if byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth = depth.saturating_add(1);
                nodes = nodes.saturating_add(1);
                if depth > MAX_RESET_JSON_DEPTH || nodes > MAX_RESET_JSON_NODES {
                    return None;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            b',' | b':' => {
                nodes = nodes.saturating_add(1);
                if nodes > MAX_RESET_JSON_NODES {
                    return None;
                }
            }
            _ => {}
        }
    }
    serde_json::from_slice(bytes).ok()
}

pub fn claude_credits(block: &Value, now: i64) -> Option<ServerProviderResetCredits> {
    if block["eligible"] != true
        || block.get("grants").is_some_and(|v| !v.is_array())
        || block
            .get("grants")
            .and_then(Value::as_array)
            .is_some_and(|grants| grants.len() > MAX_GRANTS)
        || block
            .get("next_grant_id")
            .is_some_and(|v| !v.is_null() && !v.is_string())
    {
        return None;
    }
    let live: Vec<_> = block["grants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|g| {
            g["id"].as_str().is_some_and(|s| GRANT.is_match(s))
                && g["resets_left"].as_u64().is_some()
                && ["paused", "usable_now", "gives_back_weekly"]
                    .iter()
                    .all(|k| g.get(*k).is_none_or(Value::is_boolean))
                && g.get("clears")
                    .is_none_or(|v| v.as_array().is_some_and(|a| a.len() <= MAX_CLEARS))
                && g["paused"] != true
                && g["usable_now"] == true
                && match g.get("ends_at") {
                    None | Some(Value::Null) => true,
                    Some(Value::String(s)) => {
                        TIMESTAMP.is_match(s)
                            && crate::catalog::date_millis(s).is_some_and(|expiry| expiry > now)
                    }
                    _ => false,
                }
        })
        .collect();
    let next = live.iter().find(|g| g["id"] == block["next_grant_id"]);
    let sum = |grants: &[&Value]| {
        grants.iter().fold(0u64, |sum, g| {
            sum.saturating_add(g["resets_left"].as_u64().unwrap_or(0))
        })
    };
    let mut value = json!({"availableCount":if next.is_some(){sum(&live)}else{0}});
    if let Some(next) = next {
        value["nextCreditId"] = next["id"].clone();
        if let Some(expiry) = expiry(next) {
            value["nextExpiresAt"] = json!(expiry);
        }
        let mut options = vec![];
        for (kind_id, label, description) in [
            ("session", "5-hour reset", "Refills your 5-hour limit."),
            ("weekly", "Weekly reset", "Refills your weekly limit."),
            (
                "fable",
                "Fable reset",
                "Refills your Fable allowance and gives back what Fable used on your weekly limit. It doesn't reset your whole week.",
            ),
            (
                "full",
                "Full reset",
                "Refills your 5-hour and weekly limits.",
            ),
        ] {
            let grants: Vec<_> = live
                .iter()
                .copied()
                .filter(|g| g["resets_left"].as_u64().is_some_and(|n| n > 0) && kind(g) == kind_id)
                .collect();
            let Some(target) = grants.first() else {
                continue;
            };
            let mut option = json!({"creditId":target["id"],"label":label,"description":description,"availableCount":sum(&grants)});
            if let Some(expiry) = expiry(target) {
                option["expiresAt"] = json!(expiry);
            }
            options.push(option);
        }
        value["options"] = json!(options);
    }
    serde_json::from_value(value).ok()
}
fn json_file(path: &Path) -> Result<Value, ServiceError> {
    match std::fs::read(path) {
        Ok(bytes) if bytes.len() <= 8 * 1024 * 1024 => serde_json::from_slice(&bytes).map_err(
            crate::diagnostics::mapped(concat!(module_path!(), "::error"), ServiceError::Storage),
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
        _ => Err(ServiceError::Storage),
    }
}
pub struct ClaudeResetClient {
    pub http: Arc<dyn HttpTransport>,
    pub clock: Arc<dyn ProviderClock>,
    pub platform: Platform,
}
impl ClaudeResetClient {
    fn token(&self, config: &Path) -> Result<Option<SecretString>, ServiceError> {
        if self.platform == Platform::Macos {
            return Ok(None);
        }
        let value = json_file(&config.join(".credentials.json"))?;
        Ok(value["claudeAiOauth"]["accessToken"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| Sensitive::new(s.to_owned())))
    }
    fn headers(token: &SecretString, version: &str) -> BTreeMap<String, SecretString> {
        BTreeMap::from([
            (
                "authorization".into(),
                Sensitive::new(format!("Bearer {}", token.expose())),
            ),
            (
                "anthropic-beta".into(),
                Sensitive::new("oauth-2025-04-20".into()),
            ),
            (
                "user-agent".into(),
                Sensitive::new(format!("claude-cli/{version} (external, cli)")),
            ),
        ])
    }
    pub async fn read(&self, config: &Path, version: &str) -> Option<ServerProviderResetCredits> {
        let work = async {
            let token = self.token(config).ok()??;
            let response = self
                .http
                .raw(HttpRequest {
                    method: "GET",
                    url: "https://api.anthropic.com/api/oauth/usage?cedar_ember=1&skip_spend=1"
                        .into(),
                    headers: Self::headers(&token, version),
                    body: None,
                })
                .await
                .ok()?;
            if !(200..300).contains(&response.status) {
                return None;
            }
            let body = Sensitive::new(bounded_json(response.body.expose())?);
            claude_credits(&body.expose()["cedar_ember"], self.clock.now_ms())
        };
        tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .ok()
            .flatten()
    }
    pub async fn consume(
        &self,
        config: &Path,
        account: &Path,
        version: &str,
        grant: &str,
        request: &str,
    ) -> Result<Outcome, ClaudeResetError> {
        self.consume_for_org(config, account, version, grant, request, None)
            .await
    }
    pub async fn consume_for_org(
        &self,
        config: &Path,
        account: &Path,
        version: &str,
        grant: &str,
        request: &str,
        expected_org: Option<&str>,
    ) -> Result<Outcome, ClaudeResetError> {
        if !GRANT.is_match(grant) || !REQUEST.is_match(request) {
            return Err(ClaudeResetError::MalformedCredit);
        }
        let token = self
            .token(config)
            .map_err(|_| ClaudeResetError::LoginUnreadable)?
            .ok_or(ClaudeResetError::SignedOut)?;
        let account = json_file(account).map_err(|_| ClaudeResetError::AccountUnreadable)?;
        let org = account["oauthAccount"]["organizationUuid"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= MAX_ORG_LEN && !s.chars().any(char::is_control))
            .ok_or(ClaudeResetError::SignedOut)?;
        if expected_org.is_some_and(|expected| expected.trim() != org) {
            return Err(ClaudeResetError::SignedOut);
        }
        let mut url = url::Url::parse("https://api.anthropic.com")
            .map_err(|_| ClaudeResetError::RequestFailed)?;
        url.path_segments_mut()
            .map_err(|_| ClaudeResetError::RequestFailed)?
            .extend(["api", "organizations", org, "reset_rate_limits"]);
        let mut headers = Self::headers(&token, version);
        headers.insert(
            "content-type".into(),
            Sensitive::new("application/json".into()),
        );
        let response = tokio::time::timeout(
            Duration::from_secs(25),
            self.http.raw(HttpRequest {
                method: "POST",
                url: url.into(),
                headers,
                body: Some(Sensitive::new(
                    json!({"program":"cedar_ember","grant_id":grant,"request_id":request})
                        .to_string(),
                )),
            }),
        )
        .await
        .map_err(|_| ClaudeResetError::RequestFailed)?
        .map_err(|_| ClaudeResetError::RequestFailed)?;
        match response.status {
            429 => return Err(ClaudeResetError::RateLimited),
            401 | 403 => return Err(ClaudeResetError::SignedOut),
            200..300 => {}
            _ => return Err(ClaudeResetError::RequestFailed),
        }
        let body = Sensitive::new(
            bounded_json(response.body.expose()).ok_or(ClaudeResetError::RequestFailed)?,
        );
        match body
            .expose()
            .as_object()
            .and_then(|o| o.get("result"))
            .and_then(Value::as_str)
        {
            Some("reset") => Ok(Outcome::Reset),
            Some("not_limited") => Ok(Outcome::NothingToReset),
            Some("already_used") => Ok(Outcome::AlreadyRedeemed),
            Some("ineligible") => Ok(Outcome::NoCredit),
            Some("cooldown") => Err(ClaudeResetError::CoolingDown),
            Some("unavailable") => Err(ClaudeResetError::Unconfirmed),
            _ => Err(ClaudeResetError::RequestFailed),
        }
    }
}

#[cfg(test)]
mod r4_flight_state_machine_tests {
    //! Direct tests of the guards that no black-box test can reach: the instructions between
    //! "task holds the serial lock" and "POST starts" are a few instructions wide.
    use super::*;

    fn flight(id: u64, waiters: usize, started: bool) -> (ActiveFlight, Arc<Notify>) {
        let (_tx, rx) = watch::channel(None);
        let no_waiters = Arc::new(Notify::new());
        (
            ActiveFlight {
                id,
                rx,
                waiters,
                started,
                no_waiters: no_waiters.clone(),
            },
            no_waiters,
        )
    }
    fn slot_with(key: &str, id: u64, waiters: usize, started: bool) -> Arc<AccountSlot> {
        let slot = Arc::new(AccountSlot::default());
        slot.in_flight
            .lock()
            .unwrap()
            .insert(key.into(), flight(id, waiters, started).0);
        slot
    }
    fn entry(slot: &AccountSlot, key: &str) -> Option<(u64, usize, bool)> {
        slot.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .map(|f| (f.id, f.waiters, f.started))
    }

    #[test]
    fn commit_refuses_a_stale_flight_id_without_touching_the_newer_flight() {
        let slot = slot_with("b", 2, 1, false);
        assert!(!slot.commit_flight_start("b", 1, &AtomicBool::new(false)));
        assert_eq!(entry(&slot, "b"), Some((2, 1, false)));
    }
    #[test]
    fn commit_refuses_a_flight_without_callers() {
        let slot = slot_with("b", 1, 0, false);
        assert!(!slot.commit_flight_start("b", 1, &AtomicBool::new(false)));
        assert_eq!(entry(&slot, "b"), Some((1, 0, false)));
    }
    #[test]
    fn commit_refuses_after_shutdown_and_when_the_entry_is_gone() {
        let slot = slot_with("b", 1, 1, false);
        assert!(!slot.commit_flight_start("b", 1, &AtomicBool::new(true)));
        assert_eq!(entry(&slot, "b"), Some((1, 1, false)));
        assert!(!slot.commit_flight_start("other", 1, &AtomicBool::new(false)));
    }
    #[test]
    fn commit_marks_started_and_a_started_flight_survives_its_last_caller() {
        let slot = slot_with("b", 1, 1, false);
        assert!(slot.commit_flight_start("b", 1, &AtomicBool::new(false)));
        assert_eq!(entry(&slot, "b"), Some((1, 1, true)));
        drop(WaiterGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
        });
        assert_eq!(
            entry(&slot, "b"),
            Some((1, 0, true)),
            "started flight must stay joinable"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn last_caller_of_an_unstarted_flight_evicts_it_and_wakes_the_task() {
        let slot = Arc::new(AccountSlot::default());
        let (f, no_waiters) = flight(1, 1, false);
        slot.in_flight.lock().unwrap().insert("b".into(), f);
        let notified = no_waiters.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(WaiterGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
        });
        assert_eq!(entry(&slot, "b"), None);
        tokio::time::timeout(Duration::from_secs(1), notified)
            .await
            .expect("eviction must notify the queued task");
    }
    #[test]
    fn a_stale_waiter_guard_never_touches_a_newer_flight() {
        let slot = slot_with("b", 2, 1, false);
        drop(WaiterGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
        });
        assert_eq!(entry(&slot, "b"), Some((2, 1, false)));
    }
    #[test]
    fn is_flight_live_requires_the_same_id_and_a_caller() {
        let slot = slot_with("b", 2, 1, false);
        assert!(slot.is_flight_live("b", 2));
        assert!(!slot.is_flight_live("b", 1));
        assert!(!slot.is_flight_live("other", 2));
        slot.in_flight.lock().unwrap().get_mut("b").unwrap().waiters = 0;
        assert!(!slot.is_flight_live("b", 2));
    }
    #[test]
    fn remove_if_owned_only_removes_its_own_flight() {
        let slot = slot_with("b", 2, 1, true);
        let (tx, _rx) = watch::channel(None);
        let guard = FlightGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
            tx: Some(tx),
        };
        guard.remove_if_owned();
        assert_eq!(entry(&slot, "b"), Some((2, 1, true)));
        drop(guard); // Drop path also uses remove_if_owned
        assert_eq!(entry(&slot, "b"), Some((2, 1, true)));
    }
    #[tokio::test]
    async fn repress_after_eviction_gets_a_new_flight_id() {
        let coordinator = ResetCreditCoordinator::default();
        let press = || {
            coordinator.redeem(
                "account",
                "credit",
                |_| std::future::pending::<Result<Outcome, ()>>(),
                |_| true,
                (),
            )
        };
        let mut first = Box::pin(press());
        assert!(futures::poll!(first.as_mut()).is_pending());
        let slot = coordinator.accounts.lock().await["account"].clone();
        let first_id = entry(&slot, "credit").unwrap().0;
        drop(first);

        let mut second = Box::pin(press());
        assert!(futures::poll!(second.as_mut()).is_pending());
        assert_ne!(entry(&slot, "credit").unwrap().0, first_id);
    }

    #[test]
    fn poisoned_in_flight_lock_does_not_wedge_commit_or_drop() {
        let slot = slot_with("b", 1, 1, false);
        let poisoner = slot.clone();
        let _ = std::thread::spawn(move || {
            let _held = poisoner.in_flight.lock().unwrap();
            panic!("poison the in_flight mutex");
        })
        .join();
        assert!(slot.in_flight.is_poisoned());
        assert!(slot.is_flight_live("b", 1));
        assert!(slot.commit_flight_start("b", 1, &AtomicBool::new(false)));
        drop(WaiterGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
        });
        assert_eq!(entry(&slot, "b"), Some((1, 0, true)));
        let (tx, _rx) = watch::channel(None);
        FlightGuard {
            slot: slot.clone(),
            credit_key: "b".into(),
            flight_id: 1,
            tx: Some(tx),
        }
        .remove_if_owned();
        assert_eq!(entry(&slot, "b"), None);
    }
}
