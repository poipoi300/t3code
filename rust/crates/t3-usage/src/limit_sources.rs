use crate::{Error, limits::LimitSourceProbe};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex as StdMutex},
};
use t3_contracts::provider_usage_limits::{
    ProviderConsumeResetCreditOutcome, ProviderConsumeResetCreditResult, UsageLimitSourceSnapshot,
};
use tokio::sync::{Mutex, watch};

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
const STALLED: &str = "The hub did not answer within 15 seconds.";
/// The `UsageLimitSourceError` detail a probe failure carries. A probe's `Error::Probe` text is
/// published to clients, so it must be client-safe (the hub client's fixed texts are).
fn detail(error: Error) -> String {
    match error {
        Error::Probe(detail) => detail,
        _ => "The hub management request failed.".into(),
    }
}

type InFlightResult = Result<ProviderConsumeResetCreditResult, String>;
type InFlightMap =
    Arc<StdMutex<BTreeMap<(String, String), watch::Receiver<Option<InFlightResult>>>>>;

struct InFlightGuard {
    map: InFlightMap,
    key: (String, String),
    tx: Option<watch::Sender<Option<InFlightResult>>>,
}
impl InFlightGuard {
    fn finish(mut self, result: InFlightResult) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Some(result));
        }
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.remove(&self.key);
    }
}
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.tx.take().is_some() {
            let mut map = self
                .map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            map.remove(&self.key);
        }
    }
}

pub struct UsageLimitSources {
    probe: Arc<dyn LimitSourceProbe>,
    lock: Mutex<()>,
    in_flight: InFlightMap,
    snapshots: watch::Sender<Vec<UsageLimitSourceSnapshot>>,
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
            lock: Mutex::new(()),
            in_flight: Arc::new(StdMutex::new(BTreeMap::new())),
            snapshots,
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
    pub async fn consume_reset_credit(
        &self,
        configs: &[SourceConfig],
        source_id: &str,
        account_id: &str,
        credit_id: &str,
        checked_at: &str,
    ) -> Result<ProviderConsumeResetCreditResult, Error> {
        let key = (source_id.to_owned(), account_id.to_owned());
        let guard = loop {
            let existing = {
                let mut map = self
                    .in_flight
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(rx) = map.get(&key) {
                    Some(rx.clone())
                } else {
                    let (tx, rx) = watch::channel(None);
                    map.insert(key.clone(), rx);
                    drop(map);
                    break InFlightGuard {
                        map: self.in_flight.clone(),
                        key,
                        tx: Some(tx),
                    };
                }
            };
            if let Some(mut rx) = existing
                && let Ok(value) = rx.wait_for(Option::is_some).await
                && let Some(result) = value.clone()
            {
                return match result {
                    Ok(mut ok) => {
                        if ok.outcome == ProviderConsumeResetCreditOutcome::Reset {
                            ok.outcome = ProviderConsumeResetCreditOutcome::AlreadyRedeemed;
                        }
                        Ok(ok)
                    }
                    Err(detail) => Err(Error::Probe(detail)),
                };
            }
        };
        let result = self
            .consume_reset_credit_leader(configs, source_id, account_id, credit_id, checked_at)
            .await;
        guard.finish(result.as_ref().cloned().map_err(|error| match error {
            Error::Probe(detail) => detail.clone(),
            _ => "The hub management request failed.".into(),
        }));
        result
    }
    async fn consume_reset_credit_leader(
        &self,
        configs: &[SourceConfig],
        source_id: &str,
        account_id: &str,
        credit_id: &str,
        checked_at: &str,
    ) -> Result<ProviderConsumeResetCreditResult, Error> {
        let _guard = self.lock.lock().await;
        let config = configs
            .iter()
            .find(|c| c.id == source_id && c.enabled)
            .ok_or_else(|| Error::Probe("The usage limit source is missing or disabled.".into()))?;
        if config.management_key.is_empty() {
            return Err(Error::Probe(config.missing_key().into()));
        }
        // Refuse a credit id known to belong to another account or source.
        let current_snapshots = self.current();
        let owned_by_target = current_snapshots
            .iter()
            .filter(|s| s.id.0 == source_id)
            .flat_map(|s| s.accounts.iter())
            .any(|a| a.id.0 == account_id && account_has_credit(a, credit_id));
        let owned_by_other = current_snapshots.iter().any(|s| {
            s.accounts.iter().any(|a| {
                (s.id.0 != source_id || a.id.0 != account_id) && account_has_credit(a, credit_id)
            })
        });
        if owned_by_other && !owned_by_target {
            return Err(Error::Probe(
                "That reset credit does not belong to this account.".into(),
            ));
        }
        let result = tokio::time::timeout(
            HUB_CEILING,
            self.probe
                .consume(&config.url, &config.management_key, account_id, credit_id),
        )
        .await
        .map_err(|_| Error::Probe(STALLED.into()))?
        .map_err(|error| Error::Probe(detail(error)))?;
        let snapshot = self.read_source(config, checked_at).await?;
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
