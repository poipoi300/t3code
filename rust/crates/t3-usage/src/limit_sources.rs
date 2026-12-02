use crate::{Error, limits::LimitSourceProbe};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use t3_contracts::provider_usage_limits::{
    ProviderConsumeResetCreditOutcome, ProviderConsumeResetCreditResult, UsageLimitSourceSnapshot,
};
use tokio::sync::{Mutex, Notify, watch};

/// The caller resolves secret references before supplying the management key.
#[derive(Clone)]
pub struct SourceConfig {
    pub id: String,
    pub label: String,
    pub url: String,
    pub management_key: String,
    pub enabled: bool,
    /// The saved key is a secret-provider reference, so an empty key means it could not be read.
    pub key_is_reference: bool,
}
impl SourceConfig {
    /// TypeScript `missingManagementKey`.
    fn missing_key(&self) -> &'static str {
        if self.key_is_reference {
            "Could not read the management key from its secret provider."
        } else {
            "No management key configured."
        }
    }
}
const HUB_CEILING: std::time::Duration = std::time::Duration::from_secs(15);
/// Hub redemption runs up to three bounded management calls (`auth-files`, `api-call`, and the
/// best-effort `reset-quota` cooldown clear, each bounded to 15s by the hub client). Give the
/// outer safety ceiling room for all three so a stalled `reset-quota` hits its own 15s timeout
/// and still reports `reset` with its cooldown warning instead of failing the redemption.
const HUB_CONSUME_CEILING: std::time::Duration = std::time::Duration::from_secs(60);
const STALLED: &str = "The hub did not answer within 15 seconds.";
const CONSUME_STALLED: &str = "The hub did not answer in time to confirm the reset.";
const ABORTED: &str = "Could not confirm the hub reset. Refresh to check.";
/// The `UsageLimitSourceError` detail a probe failure carries. A probe's `Error::Probe` text is
/// published to clients, so it must be client-safe (the hub client's fixed texts are).
fn detail(error: Error) -> String {
    match error {
        Error::Probe(detail) => detail,
        _ => "The hub management request failed.".into(),
    }
}

type InFlightKey = (String, String, String);
type InFlightResult = Result<ProviderConsumeResetCreditResult, String>;
struct ActiveHubFlight {
    id: u64,
    rx: watch::Receiver<Option<InFlightResult>>,
    waiters: usize,
    started: bool,
    no_waiters: Arc<Notify>,
}
type InFlightMap = Arc<StdMutex<BTreeMap<InFlightKey, ActiveHubFlight>>>;
struct HubWaiterGuard {
    map: InFlightMap,
    key: InFlightKey,
    flight_id: u64,
}
impl Drop for HubWaiterGuard {
    fn drop(&mut self) {
        let notify = {
            let mut map = self
                .map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(flight) = map.get_mut(&self.key)
                && flight.id == self.flight_id
            {
                flight.waiters = flight.waiters.saturating_sub(1);
                if flight.waiters == 0 && !flight.started {
                    // Atomically evict the unstarted flight when its last caller leaves so a
                    // concurrent repress starts a fresh flight instead of joining a dying one.
                    map.remove(&self.key).map(|f| f.no_waiters)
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

struct InFlightGuard {
    map: InFlightMap,
    key: InFlightKey,
    flight_id: u64,
    tx: Option<watch::Sender<Option<InFlightResult>>>,
}
impl InFlightGuard {
    fn remove_if_owned(&self) {
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if map
            .get(&self.key)
            .is_some_and(|flight| flight.id == self.flight_id)
        {
            map.remove(&self.key);
        }
    }
    fn finish(mut self, result: InFlightResult) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
        self.remove_if_owned();
    }
}
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.tx.take().is_some() {
            self.remove_if_owned();
        }
    }
}

#[derive(Clone)]
pub struct UsageLimitSources {
    probe: Arc<dyn LimitSourceProbe>,
    lock: Arc<Mutex<()>>,
    in_flight: InFlightMap,
    next_flight_id: Arc<AtomicU64>,
    snapshots: Arc<watch::Sender<Vec<UsageLimitSourceSnapshot>>>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    tasks: Arc<StdMutex<Vec<tokio::task::JoinHandle<()>>>>,
}
pub fn hub_pool_reset_at(
    sources: &[UsageLimitSourceSnapshot],
    driver: &str,
    model: Option<&str>,
    now: f64,
) -> Option<String> {
    let mut earliest: Option<f64> = None;
    for account in sources
        .iter()
        .flat_map(|s| &s.accounts)
        .filter(|a| a.driver.0 == driver)
    {
        if account
            .usage_limits
            .unavailable
            .as_ref()
            .is_some_and(Option::is_some)
        {
            return None;
        }
        let mut recovers: Option<f64> = None;
        for window in account.usage_limits.windows.iter().filter(|w| matches!(&w.used_percent, t3_contracts::speech::SpeechNumber::Finite(n) if f64::from(n.clone()) >= 100.0) && crate::limits::window_limits_model(w,model)) {
            let reset = crate::timestamp_ms(&window.resets_at.as_ref()?.as_ref()?.0)?;
            recovers = Some(recovers.map_or(reset, |r| r.max(reset)));
        }
        let recovers = recovers.filter(|r| *r > now)?;
        earliest = Some(earliest.map_or(recovers, |r| r.min(recovers)));
    }
    earliest.map(crate::iso)
}
impl UsageLimitSources {
    pub async fn reset_at(
        &self,
        configs: &[SourceConfig],
        driver: &str,
        endpoint: &str,
        model: Option<&str>,
        clock: &dyn crate::service::Clock,
    ) -> Option<String> {
        let at_endpoint = || {
            self.current()
                .into_iter()
                .filter(|s| {
                    s.origin
                        .as_ref()
                        .and_then(Option::as_ref)
                        .is_some_and(|o| o.0 == endpoint)
                })
                .collect::<Vec<_>>()
        };
        if at_endpoint().is_empty() {
            return None;
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.refresh(configs, &crate::iso(clock.now_ms())),
        )
        .await;
        hub_pool_reset_at(&at_endpoint(), driver, model, clock.now_ms())
    }
    pub fn new(probe: Arc<dyn LimitSourceProbe>) -> Self {
        let (snapshots, _) = watch::channel(vec![]);
        Self {
            probe,
            lock: Arc::new(Mutex::new(())),
            in_flight: Arc::new(StdMutex::new(BTreeMap::new())),
            next_flight_id: Arc::new(AtomicU64::new(1)),
            snapshots: Arc::new(snapshots),
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            tasks: Arc::new(StdMutex::new(Vec::new())),
        }
    }
    fn is_flight_live(&self, key: &InFlightKey, flight_id: u64) -> bool {
        let map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.get(key)
            .is_some_and(|flight| flight.id == flight_id && flight.waiters > 0)
    }
    fn commit_flight_start(&self, key: &InFlightKey, flight_id: u64) -> bool {
        let mut map = self
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.shutdown.load(Ordering::SeqCst) {
            return false;
        }
        let Some(flight) = map.get_mut(key) else {
            return false;
        };
        if flight.id != flight_id || flight.waiters == 0 {
            return false;
        }
        flight.started = true;
        true
    }
    /// Stops accepting new hub redemptions, cancels queued unsent ones immediately, and waits
    /// up to `grace` for in-flight hub redemptions to finish before aborting and joining them.
    pub async fn shutdown(&self, grace: std::time::Duration) {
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
    pub fn current(&self) -> Vec<UsageLimitSourceSnapshot> {
        self.snapshots.borrow().clone()
    }
    pub fn subscribe(&self) -> watch::Receiver<Vec<UsageLimitSourceSnapshot>> {
        self.snapshots.subscribe()
    }
    fn publish(&self, next: Vec<UsageLimitSourceSnapshot>) {
        self.snapshots.send_if_modified(|held| {
            if held == &next {
                false
            } else {
                *held = next;
                true
            }
        });
    }
    async fn read_source(
        &self,
        config: &SourceConfig,
        checked_at: &str,
    ) -> Result<UsageLimitSourceSnapshot, Error> {
        let label = if !config.label.is_empty() {
            config.label.clone()
        } else {
            url::Url::parse(&config.url)
                .ok()
                .and_then(|u| {
                    u.host_str()
                        .map(|h| u.port().map(|p| format!("{h}:{p}")).unwrap_or(h.into()))
                })
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    if config.id.trim().is_empty() {
                        "Usage limit source".into()
                    } else {
                        config.id.trim().into()
                    }
                })
        };
        let mut snapshot = json!({"id":config.id,"kind":"cliproxy","label":label,"checkedAt":checked_at,"accounts":[]});
        if let Ok(url) = url::Url::parse(&config.url)
            && matches!(url.scheme(), "http" | "https")
        {
            snapshot["origin"] = json!(url.origin().ascii_serialization());
        }
        if config.management_key.is_empty() {
            snapshot["error"] = json!(config.missing_key());
        } else {
            // The hub client bounds each request; this ceiling also bounds a probe that stalls.
            match tokio::time::timeout(
                HUB_CEILING,
                self.probe.accounts(&config.url, &config.management_key),
            )
            .await
            {
                Ok(Ok(accounts)) => snapshot["accounts"] = serde_json::to_value(accounts)?,
                Ok(Err(error)) => {
                    t3_contracts::log::debug!("usage limit source read failed");
                    snapshot["error"] = json!(detail(error));
                }
                Err(_) => snapshot["error"] = json!(STALLED),
            }
        }
        Ok(serde_json::from_value(snapshot)?)
    }
    pub async fn refresh(&self, configs: &[SourceConfig], checked_at: &str) -> Result<(), Error> {
        let _guard = self.lock.lock().await;
        let mut snapshots = vec![];
        // Configuration order owns display order, even when an earlier source fails.
        for config in configs.iter().filter(|c| c.enabled) {
            snapshots.push(self.read_source(config, checked_at).await?);
        }
        self.publish(snapshots);
        Ok(())
    }
    fn publish_source(&self, source_id: &str, snapshot: UsageLimitSourceSnapshot) {
        let current = self.current();
        let mut replaced = false;
        let mut next: Vec<_> = current
            .into_iter()
            .map(|s| {
                if s.id.0 == source_id {
                    replaced = true;
                    snapshot.clone()
                } else {
                    s
                }
            })
            .collect();
        if !replaced {
            next.push(snapshot);
        }
        self.publish(next);
    }
    pub async fn consume_reset_credit(
        &self,
        configs: &[SourceConfig],
        source_id: &str,
        account_id: &str,
        credit_id: &str,
        checked_at: &str,
    ) -> Result<ProviderConsumeResetCreditResult, Error> {
        if self.shutdown.load(Ordering::SeqCst) {
            return Err(Error::Probe(ABORTED.into()));
        }
        let key = (
            source_id.to_owned(),
            account_id.to_owned(),
            credit_id.to_owned(),
        );
        let (is_leader, mut rx, _waiter) = {
            let mut map = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(flight) = map.get_mut(&key) {
                flight.waiters += 1;
                let waiter = HubWaiterGuard {
                    map: self.in_flight.clone(),
                    key: key.clone(),
                    flight_id: flight.id,
                };
                (false, flight.rx.clone(), waiter)
            } else {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.shutdown.load(Ordering::SeqCst) {
                    return Err(Error::Probe(ABORTED.into()));
                }
                let flight_id = self.next_flight_id.fetch_add(1, Ordering::Relaxed);
                let (tx, rx) = watch::channel(None);
                let no_waiters = Arc::new(Notify::new());
                map.insert(
                    key.clone(),
                    ActiveHubFlight {
                        id: flight_id,
                        rx: rx.clone(),
                        waiters: 1,
                        started: false,
                        no_waiters: no_waiters.clone(),
                    },
                );
                let waiter = HubWaiterGuard {
                    map: self.in_flight.clone(),
                    key: key.clone(),
                    flight_id,
                };
                let guard = InFlightGuard {
                    map: self.in_flight.clone(),
                    key: key.clone(),
                    flight_id,
                    tx: Some(tx),
                };
                let task_self = self.clone();
                let task_configs = configs.to_vec();
                let task_source_id = source_id.to_owned();
                let task_account_id = account_id.to_owned();
                let task_credit_id = credit_id.to_owned();
                let task_checked_at = checked_at.to_owned();
                let task_key = key;
                // Spawn a server-owned task that stays cancellable while queued behind `self.lock`
                // and detaches only once the upstream hub consume request starts.
                let handle = tokio::spawn(async move {
                    let result = task_self
                        .consume_reset_credit_leader(
                            &task_configs,
                            &task_source_id,
                            &task_account_id,
                            &task_credit_id,
                            &task_checked_at,
                            &task_key,
                            flight_id,
                            no_waiters,
                        )
                        .await;
                    guard.finish(result.as_ref().cloned().map_err(|error| match error {
                        Error::Probe(detail) => detail.clone(),
                        _ => "The hub management request failed.".into(),
                    }));
                });
                tasks.retain(|h| !h.is_finished());
                tasks.push(handle);
                (true, rx, waiter)
            }
        };
        let Ok(value) = rx.wait_for(Option::is_some).await else {
            return Err(Error::Probe(ABORTED.into()));
        };
        match value.clone() {
            Some(Ok(mut ok)) => {
                if !is_leader && ok.outcome == ProviderConsumeResetCreditOutcome::Reset {
                    ok.outcome = ProviderConsumeResetCreditOutcome::AlreadyRedeemed;
                }
                Ok(ok)
            }
            Some(Err(detail)) => Err(Error::Probe(detail)),
            None => Err(Error::Probe(ABORTED.into())),
        }
    }
    #[allow(clippy::too_many_arguments)]
    async fn consume_reset_credit_leader(
        &self,
        configs: &[SourceConfig],
        source_id: &str,
        account_id: &str,
        credit_id: &str,
        checked_at: &str,
        key: &InFlightKey,
        flight_id: u64,
        no_waiters: Arc<Notify>,
    ) -> Result<ProviderConsumeResetCreditResult, Error> {
        let _guard = loop {
            let shutdown_notified = self.shutdown_notify.notified();
            tokio::pin!(shutdown_notified);
            shutdown_notified.as_mut().enable();
            let no_waiters_notified = no_waiters.notified();
            tokio::pin!(no_waiters_notified);
            no_waiters_notified.as_mut().enable();
            if self.shutdown.load(Ordering::SeqCst) || !self.is_flight_live(key, flight_id) {
                return Err(Error::Probe(ABORTED.into()));
            }
            tokio::select! {
                biased;
                _ = &mut shutdown_notified => return Err(Error::Probe(ABORTED.into())),
                _ = &mut no_waiters_notified => {
                    if !self.is_flight_live(key, flight_id) {
                        return Err(Error::Probe(ABORTED.into()));
                    }
                }
                guard = self.lock.lock() => break guard,
            }
        };
        if self.shutdown.load(Ordering::SeqCst) || !self.is_flight_live(key, flight_id) {
            return Err(Error::Probe(ABORTED.into()));
        }
        let config = configs
            .iter()
            .find(|c| c.id == source_id && c.enabled)
            .ok_or_else(|| Error::Probe("The usage limit source is missing or disabled.".into()))?;
        if config.management_key.is_empty() {
            return Err(Error::Probe(config.missing_key().into()));
        }
        // Verify that the requested credit is actually advertised on this source and account
        // before sending any upstream redemption request.
        let mut current_snapshots = self.current();
        let has_clean_source = current_snapshots
            .iter()
            .any(|s| s.id.0 == source_id && s.error.as_ref().and_then(Option::as_ref).is_none());
        if !has_clean_source {
            let fetched = self.read_source(config, checked_at).await?;
            let fetch_error = fetched
                .error
                .as_ref()
                .and_then(Option::as_ref)
                .map(|e| e.0.clone());
            self.publish_source(source_id, fetched);
            if let Some(error) = fetch_error {
                return Err(Error::Probe(error));
            }
            current_snapshots = self.current();
        }
        let owned_by_target = current_snapshots
            .iter()
            .filter(|s| s.id.0 == source_id)
            .flat_map(|s| s.accounts.iter())
            .any(|a| a.id.0 == account_id && account_has_credit(a, credit_id));
        if !owned_by_target {
            let owned_by_other = current_snapshots.iter().any(|s| {
                s.accounts.iter().any(|a| {
                    (s.id.0 != source_id || a.id.0 != account_id)
                        && account_has_credit(a, credit_id)
                })
            });
            let message = if owned_by_other {
                "That reset credit does not belong to this account."
            } else {
                "That reset credit is not available on this account."
            };
            return Err(Error::Probe(message.into()));
        }
        // Atomically commit to starting the upstream hub POST under `in_flight` lock; once
        // committed, caller drops will no longer evict this flight.
        if !self.commit_flight_start(key, flight_id) {
            return Err(Error::Probe(ABORTED.into()));
        }
        let result = tokio::time::timeout(
            HUB_CONSUME_CEILING,
            self.probe
                .consume(&config.url, &config.management_key, account_id, credit_id),
        )
        .await
        .map_err(|_| Error::Probe(CONSUME_STALLED.into()))?
        .map_err(|error| Error::Probe(detail(error)))?;
        let snapshot = self.read_source(config, checked_at).await?;
        self.publish_source(source_id, snapshot);
        Ok(result)
    }
}

fn account_has_credit(
    account: &t3_contracts::provider_usage_limits::UsageLimitSourceAccount,
    credit_id: &str,
) -> bool {
    let Some(credits) = account
        .usage_limits
        .reset_credits
        .as_ref()
        .and_then(Option::as_ref)
    else {
        return false;
    };
    credits
        .next_credit_id
        .as_ref()
        .and_then(Option::as_ref)
        .is_some_and(|id| id.0 == credit_id)
        || credits
            .options
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|options| options.iter().any(|o| o.credit_id.0 == credit_id))
}

#[cfg(test)]
mod r4_flight_state_machine_tests {
    use super::*;
    use crate::sources::ProbeFuture;
    use t3_contracts::provider_usage_limits::UsageLimitSourceAccount;

    struct Dead;
    impl LimitSourceProbe for Dead {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async { Err(Error::Probe("unused".into())) })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            Box::pin(async { Err(Error::Probe("unused".into())) })
        }
    }
    fn key() -> InFlightKey {
        ("s".into(), "a".into(), "c".into())
    }
    fn flight(id: u64, waiters: usize, started: bool) -> (ActiveHubFlight, Arc<Notify>) {
        let (_tx, rx) = watch::channel(None);
        let no_waiters = Arc::new(Notify::new());
        (
            ActiveHubFlight {
                id,
                rx,
                waiters,
                started,
                no_waiters: no_waiters.clone(),
            },
            no_waiters,
        )
    }
    fn sources_with(id: u64, waiters: usize, started: bool) -> UsageLimitSources {
        let s = UsageLimitSources::new(Arc::new(Dead));
        s.in_flight
            .lock()
            .unwrap()
            .insert(key(), flight(id, waiters, started).0);
        s
    }
    fn entry(s: &UsageLimitSources) -> Option<(u64, usize, bool)> {
        s.in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key())
            .map(|f| (f.id, f.waiters, f.started))
    }

    #[test]
    fn commit_refuses_a_stale_flight_id_without_touching_the_newer_flight() {
        let s = sources_with(2, 1, false);
        assert!(!s.commit_flight_start(&key(), 1));
        assert_eq!(entry(&s), Some((2, 1, false)));
    }
    #[test]
    fn commit_refuses_a_flight_without_callers() {
        let s = sources_with(1, 0, false);
        assert!(!s.commit_flight_start(&key(), 1));
        assert_eq!(entry(&s), Some((1, 0, false)));
    }
    #[test]
    fn commit_refuses_after_shutdown() {
        let s = sources_with(1, 1, false);
        s.shutdown.store(true, Ordering::SeqCst);
        assert!(!s.commit_flight_start(&key(), 1));
        assert_eq!(entry(&s), Some((1, 1, false)));
    }
    #[test]
    fn commit_marks_started_and_a_started_flight_survives_its_last_caller() {
        let s = sources_with(1, 1, false);
        assert!(s.commit_flight_start(&key(), 1));
        assert_eq!(entry(&s), Some((1, 1, true)));
        drop(HubWaiterGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
        });
        assert_eq!(
            entry(&s),
            Some((1, 0, true)),
            "started flight must stay joinable"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn last_caller_of_an_unstarted_flight_evicts_it_and_wakes_the_task() {
        let s = UsageLimitSources::new(Arc::new(Dead));
        let (f, no_waiters) = flight(1, 1, false);
        s.in_flight.lock().unwrap().insert(key(), f);
        let notified = no_waiters.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        drop(HubWaiterGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
        });
        assert_eq!(entry(&s), None);
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("eviction must notify the queued task");
    }
    #[test]
    fn a_stale_waiter_guard_never_touches_a_newer_flight() {
        let s = sources_with(2, 1, false);
        drop(HubWaiterGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
        });
        assert_eq!(entry(&s), Some((2, 1, false)));
    }
    #[test]
    fn is_flight_live_requires_the_same_id_and_a_caller() {
        let s = sources_with(2, 1, false);
        assert!(s.is_flight_live(&key(), 2));
        assert!(!s.is_flight_live(&key(), 1));
        assert!(!s.is_flight_live(&("x".into(), "a".into(), "c".into()), 2));
        s.in_flight.lock().unwrap().get_mut(&key()).unwrap().waiters = 0;
        assert!(!s.is_flight_live(&key(), 2));
    }
    #[test]
    fn remove_if_owned_only_removes_its_own_flight() {
        let s = sources_with(2, 1, true);
        let (tx, _rx) = watch::channel(None);
        let guard = InFlightGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
            tx: Some(tx),
        };
        guard.remove_if_owned();
        assert_eq!(entry(&s), Some((2, 1, true)));
        drop(guard);
        assert_eq!(entry(&s), Some((2, 1, true)));
    }
    #[tokio::test]
    async fn repress_after_eviction_gets_a_new_flight_id() {
        use std::task::{Context, Waker};

        let sources = UsageLimitSources::new(Arc::new(Dead));
        let press = || sources.consume_reset_credit(&[], "s", "a", "c", "");
        let mut context = Context::from_waker(Waker::noop());
        let mut first = Box::pin(press());
        assert!(first.as_mut().poll(&mut context).is_pending());
        let first_id = entry(&sources).unwrap().0;
        drop(first);

        let mut second = Box::pin(press());
        assert!(second.as_mut().poll(&mut context).is_pending());
        assert_ne!(entry(&sources).unwrap().0, first_id);
    }

    #[test]
    fn poisoned_in_flight_lock_does_not_wedge_commit_or_drop() {
        let s = sources_with(1, 1, false);
        let map = s.in_flight.clone();
        let _ = std::thread::spawn(move || {
            let _held = map.lock().unwrap();
            panic!("poison the in_flight mutex");
        })
        .join();
        assert!(s.in_flight.is_poisoned());
        assert!(s.is_flight_live(&key(), 1));
        assert!(s.commit_flight_start(&key(), 1));
        drop(HubWaiterGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
        });
        assert_eq!(entry(&s), Some((1, 0, true)));
        let (tx, _rx) = watch::channel(None);
        InFlightGuard {
            map: s.in_flight.clone(),
            key: key(),
            flight_id: 1,
            tx: Some(tx),
        }
        .remove_if_owned();
        assert_eq!(entry(&s), None);
    }
}
