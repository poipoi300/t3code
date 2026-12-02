#![allow(clippy::unwrap_used)]
use serde_json::json;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Waker},
    time::Duration,
};
use t3_contracts::provider_usage_limits::{
    ProviderConsumeResetCreditOutcome as Outcome, ProviderConsumeResetCreditResult,
    UsageLimitSourceAccount,
};
use t3_usage::{
    Error,
    limit_sources::{SourceConfig, UsageLimitSources, hub_pool_reset_at},
    limits::LimitSourceProbe,
    sources::ProbeFuture,
};
const AT: &str = "2026-08-01T10:00:00.000Z";

fn iso(ms: f64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}
fn pool(
    windows: serde_json::Value,
) -> t3_contracts::provider_usage_limits::UsageLimitSourceSnapshot {
    serde_json::from_value(json!({"id":"hub","kind":"cliproxy","label":"hub","origin":"http://hub.test","checkedAt":AT,"accounts":windows})).unwrap()
}
fn account(driver: &str, windows: serde_json::Value) -> serde_json::Value {
    json!({"id":"account","driver":driver,"usageLimits":{"checkedAt":AT,"windows":windows}})
}
fn spent(id: &str, hours: u64) -> serde_json::Value {
    json!({"id":id,"kind":"weekly","label":id,"usedPercent":100,"resetsAt":iso(t3_usage::timestamp_ms(AT).unwrap()+hours as f64*3_600_000.0)})
}
#[test]
fn pool_recovers_at_the_earliest_accounts_latest_applicable_reset() {
    let cases = [
        (
            json!([
                account(
                    "claudeAgent",
                    json!([spent("five_hour", 1), spent("seven_day", 3)])
                ),
                account("claudeAgent", json!([spent("five_hour", 2)])),
                account("codex", json!([]))
            ]),
            Some("claude-haiku-5-5"),
            Some(2),
        ),
        (
            json!([
                account("claudeAgent", json!([spent("five_hour", 1)])),
                account("claudeAgent", json!([]))
            ]),
            Some("claude-haiku-5-5"),
            None,
        ),
        (
            json!([{"id":"unread","driver":"claudeAgent","usageLimits":{"checkedAt":AT,"windows":[],"unavailable":{"reason":"probeFailed"}}}]),
            None,
            None,
        ),
        (
            json!([account(
                "claudeAgent",
                json!([{ "id":"five_hour","kind":"session","label":"Session","usedPercent":100}])
            )]),
            None,
            None,
        ),
        (
            json!([account("claudeAgent", json!([spent("five_hour", 0)]))]),
            None,
            None,
        ),
        (
            json!([account("claudeAgent", json!([spent("seven_day_fable", 5)]))]),
            Some("claude-haiku-5-5"),
            None,
        ),
        (
            json!([account("claudeAgent", json!([spent("seven_day_fable", 5)]))]),
            Some("claude-fable-5-2"),
            Some(5),
        ),
        (
            json!([account("claudeAgent", json!([spent("seven_day_fable", 5)]))]),
            None,
            None,
        ),
        (
            json!([account("codex", json!([spent("five_hour", 1)]))]),
            None,
            None,
        ),
    ];
    let now = t3_usage::timestamp_ms(AT).unwrap();
    for (accounts, model, hours) in cases {
        assert_eq!(
            hub_pool_reset_at(&[pool(accounts)], "claudeAgent", model, now),
            hours.map(|h| iso(now + h as f64 * 3_600_000.0))
        );
    }
}

struct PoolProbe {
    accounts: std::sync::Mutex<Vec<UsageLimitSourceAccount>>,
    pending: std::sync::atomic::AtomicBool,
    reads: AtomicUsize,
}
impl LimitSourceProbe for PoolProbe {
    fn accounts<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            if self.pending.load(Ordering::Relaxed) {
                std::future::pending::<()>().await;
            }
            Ok(self.accounts.lock().unwrap().clone())
        })
    }
    fn consume<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
        Box::pin(std::future::pending())
    }
}
struct Clock;
impl t3_usage::service::Clock for Clock {
    fn now_ms(&self) -> f64 {
        t3_usage::timestamp_ms(AT).unwrap()
    }
}
#[tokio::test(start_paused = true)]
async fn reset_fallback_refreshes_only_a_matching_endpoint_and_bounds_stalled_refreshes() {
    let mut cached = account("claudeAgent", json!([spent("five_hour", 2)]));
    cached["usageLimits"]["windows"][0]["usedPercent"] = json!(99);
    let probe = Arc::new(PoolProbe {
        accounts: std::sync::Mutex::new(vec![serde_json::from_value(cached).unwrap()]),
        pending: std::sync::atomic::AtomicBool::new(false),
        reads: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let configs = [config("hub", "http://hub.test/path")];
    sources.refresh(&configs, AT).await.unwrap();
    assert_eq!(
        sources
            .reset_at(&configs, "claudeAgent", "http://other.test", None, &Clock)
            .await,
        None
    );
    assert_eq!(probe.reads.load(Ordering::Relaxed), 1);
    *probe.accounts.lock().unwrap() = vec![
        serde_json::from_value(account("claudeAgent", json!([spent("five_hour", 2)]))).unwrap(),
    ];
    assert_eq!(
        sources
            .reset_at(&configs, "claudeAgent", "http://hub.test", None, &Clock)
            .await,
        Some(iso(t3_usage::timestamp_ms(AT).unwrap() + 7_200_000.0))
    );
    probe.accounts.lock().unwrap()[0].usage_limits.windows[0].used_percent =
        serde_json::from_value(json!(99)).unwrap();
    sources.refresh(&configs, AT).await.unwrap();
    probe.pending.store(true, Ordering::Relaxed);
    use std::{future::Future, task::Poll};
    let mut stalled =
        Box::pin(sources.reset_at(&configs, "claudeAgent", "http://hub.test", None, &Clock));
    std::future::poll_fn(|cx| {
        assert!(stalled.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    tokio::time::advance(std::time::Duration::from_secs(5)).await;
    std::future::poll_fn(|cx| {
        assert!(
            matches!(stalled.as_mut().poll(cx), Poll::Ready(None)),
            "refresh exceeded five seconds"
        );
        Poll::Ready(())
    })
    .await;
    sources.refresh(&[], AT).await.unwrap();
    assert!(sources.current().is_empty());
}
struct PendingProbe;
impl LimitSourceProbe for PendingProbe {
    fn accounts<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
        Box::pin(std::future::pending())
    }
    fn consume<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
        Box::pin(std::future::pending())
    }
}
#[tokio::test(start_paused = true)]
async fn stalled_hub_requests_time_out_and_release_the_refresh_lock() {
    let sources = UsageLimitSources::new(Arc::new(PendingProbe));
    let configs = [config("one", "https://hub.invalid")];
    sources.refresh(&configs, AT).await.unwrap();
    assert_eq!(
        json!(sources.current())[0]["error"],
        "The hub did not answer within 15 seconds."
    );
    assert!(
        sources
            .consume_reset_credit(&configs, "one", "account", "credit", AT)
            .await
            .is_err()
    );
    sources.refresh(&[], AT).await.unwrap();
    assert!(sources.current().is_empty());
}
struct Probe {
    reads: AtomicUsize,
    consumes: AtomicUsize,
}
impl LimitSourceProbe for Probe {
    fn accounts<'a>(
        &'a self,
        url: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if url.contains("fail") {
                return Err(Error::Probe("The hub answered with HTTP 502.".into()));
            }
            Ok(vec![
                serde_json::from_value(json!({
                    "id": "account-1",
                    "driver": "codex",
                    "email": "test@example.invalid",
                    "usageLimits": {
                        "checkedAt": AT,
                        "windows": [],
                        "resetCredits": { "availableCount": 1, "nextCreditId": "credit-1" }
                    }
                }))
                .unwrap(),
            ])
        })
    }
    fn consume<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
        Box::pin(async move {
            self.consumes.fetch_add(1, Ordering::Relaxed);
            Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
        })
    }
}
fn config(id: &str, url: &str) -> SourceConfig {
    SourceConfig {
        id: id.into(),
        url: url.into(),
        label: String::new(),
        management_key: "fixture-management-key".into(),
        enabled: true,
        key_is_reference: false,
    }
}
#[tokio::test]
async fn refresh_preserves_order_reports_errors_and_publishes_only_changes() {
    let probe = Arc::new(Probe {
        reads: AtomicUsize::new(0),
        consumes: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe);
    let mut changes = sources.subscribe();
    let mut disabled = config("disabled", "https://disabled.invalid");
    disabled.enabled = false;
    sources
        .refresh(
            &[
                config("one", "https://hub.invalid:8317/path"),
                config("two", "https://fail.invalid"),
                disabled,
            ],
            AT,
        )
        .await
        .unwrap();
    changes.changed().await.unwrap();
    let current = json!(sources.current());
    assert_eq!(current.as_array().unwrap().len(), 2);
    assert_eq!(current[0]["label"], "hub.invalid:8317");
    assert_eq!(current[0]["origin"], "https://hub.invalid:8317");
    assert_eq!(current[0]["accounts"][0]["id"], "account-1");
    assert!(current[1]["error"] == "The hub answered with HTTP 502.");
    sources
        .refresh(
            &[
                config("one", "https://hub.invalid:8317/path"),
                config("two", "https://fail.invalid"),
            ],
            AT,
        )
        .await
        .unwrap();
    assert!(!changes.has_changed().unwrap());
    sources.refresh(&[], AT).await.unwrap();
    changes.changed().await.unwrap();
    assert!(sources.current().is_empty());
}

#[tokio::test]
async fn only_http_hubs_advertise_an_origin_even_when_credentials_are_missing() {
    let sources = UsageLimitSources::new(Arc::new(PendingProbe));
    let configs: Vec<_> = [
        "",
        "not a URL",
        "file:///tmp/hub",
        "https://hub.test:8317/v1",
        "ssh://host",
    ]
    .into_iter()
    .enumerate()
    .map(|(i, url)| {
        let mut config = config(&format!("source-{i}"), url);
        config.management_key.clear();
        config
    })
    .collect();
    sources.refresh(&configs, AT).await.unwrap();
    let origins: Vec<_> = sources
        .current()
        .iter()
        .map(|s| json!(s)["origin"].clone())
        .collect();
    assert_eq!(
        origins,
        vec![
            json!(null),
            json!(null),
            json!(null),
            json!("https://hub.test:8317"),
            json!(null)
        ]
    );
}
#[tokio::test]
async fn redemption_checks_config_and_refreshes_the_affected_source() {
    let probe = Arc::new(Probe {
        reads: AtomicUsize::new(0),
        consumes: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let config = config("one", "https://hub.invalid");
    assert!(
        sources
            .consume_reset_credit(&[], "one", "account-1", "credit-1", AT)
            .await
            .is_err()
    );
    sources
        .refresh(std::slice::from_ref(&config), AT)
        .await
        .unwrap();
    let result = sources
        .consume_reset_credit(&[config], "one", "account-1", "credit-1", AT)
        .await
        .unwrap();
    assert_eq!(json!(result)["outcome"], "reset");
    assert_eq!(probe.consumes.load(Ordering::Relaxed), 1);
    assert_eq!(probe.reads.load(Ordering::Relaxed), 2);
}
#[tokio::test]
async fn missing_management_key_is_a_snapshot_error_and_blocks_redemption() {
    let probe = Arc::new(Probe {
        reads: AtomicUsize::new(0),
        consumes: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let mut config = config("one", "https://hub.invalid");
    config.management_key.clear();
    sources
        .refresh(std::slice::from_ref(&config), AT)
        .await
        .unwrap();
    assert_eq!(
        json!(sources.current())[0]["error"],
        "No management key configured."
    );
    assert_eq!(probe.reads.load(Ordering::Relaxed), 0);
    assert!(
        sources
            .consume_reset_credit(&[config], "one", "a", "c", AT)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn refuses_redeeming_another_accounts_credit_id_without_calling_probe() {
    struct MultiProbe {
        consumes: AtomicUsize,
    }
    impl LimitSourceProbe for MultiProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-a" }
                        }
                    }))
                    .unwrap(),
                    serde_json::from_value(json!({
                        "id": "acct-b",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-b" }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            self.consumes.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap()) })
        }
    }
    let probe = Arc::new(MultiProbe {
        consumes: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let cfg = config("hub-a", "https://hub-a.invalid");
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();
    let err = sources
        .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-b", AT)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Probe(ref msg) if msg.contains("does not belong")));
    assert_eq!(probe.consumes.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn concurrent_redemptions_for_same_account_spend_at_most_one_credit() {
    struct GatedProbe {
        consumes: AtomicUsize,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl LimitSourceProbe for GatedProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-1" }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            Box::pin(async {
                self.consumes.fetch_add(1, Ordering::Relaxed);
                self.started.notify_one();
                self.release.notified().await;
                Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
            })
        }
    }
    let probe = Arc::new(GatedProbe {
        consumes: AtomicUsize::new(0),
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let sources = Arc::new(UsageLimitSources::new(probe.clone()));
    let cfg = config("hub-a", "https://hub-a.invalid");
    let first = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-1", AT)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), probe.started.notified())
        .await
        .expect("cold-start hub redemption must fetch snapshot and reach probe.consume (Z09)");
    let second = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-1", AT)
                .await
        }
    });
    tokio::task::yield_now().await;
    probe.release.notify_one();
    let (r1, r2) = tokio::join!(first, second);
    assert_eq!(json!(r1.unwrap().unwrap())["outcome"], "reset");
    assert_eq!(json!(r2.unwrap().unwrap())["outcome"], "alreadyRedeemed");
    assert_eq!(probe.consumes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn cancelled_hub_leader_keeps_detached_task_and_waiter_never_redeems_twice() {
    struct GatedProbe {
        consumes: AtomicUsize,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl LimitSourceProbe for GatedProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-1" }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            Box::pin(async {
                self.consumes.fetch_add(1, Ordering::SeqCst);
                self.started.notify_one();
                self.release.notified().await;
                Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
            })
        }
    }
    let probe = Arc::new(GatedProbe {
        consumes: AtomicUsize::new(0),
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let sources = Arc::new(UsageLimitSources::new(probe.clone()));
    let cfg = config("hub-a", "https://hub-a.invalid");
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();

    let first = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-1", AT)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), probe.started.notified())
        .await
        .expect("cold-start hub redemption must fetch snapshot and reach probe.consume (Z09)");

    let second = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-1", AT)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(probe.consumes.load(Ordering::SeqCst), 1);

    probe.release.notify_one();
    assert_eq!(
        json!(second.await.unwrap().unwrap())["outcome"],
        "alreadyRedeemed"
    );
    assert_eq!(probe.consumes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn refuses_unknown_credit_id_and_queues_distinct_credits_sequentially() {
    struct MultiCreditProbe {
        consumed: std::sync::Mutex<Vec<String>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl LimitSourceProbe for MultiCreditProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "claudeAgent",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": {
                                "availableCount": 2,
                                "nextCreditId": "credit-session",
                                "options": [
                                    {"creditId": "credit-session", "label": "5-hour", "description": "d", "availableCount": 1},
                                    {"creditId": "credit-weekly", "label": "Weekly", "description": "d", "availableCount": 1}
                                ]
                            }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            credit_id: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            let credit = credit_id.to_owned();
            Box::pin(async move {
                self.consumed.lock().unwrap().push(credit.clone());
                if credit == "credit-session" {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
            })
        }
    }
    let probe = Arc::new(MultiCreditProbe {
        consumed: std::sync::Mutex::new(vec![]),
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
    });
    let sources = Arc::new(UsageLimitSources::new(probe.clone()));
    let cfg = config("hub-a", "https://hub-a.invalid");
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();

    // Unknown/hostile credit IDs are refused without calling probe.consume.
    for bogus in ["not-a-real-credit", "../../x"] {
        let err = sources
            .consume_reset_credit(std::slice::from_ref(&cfg), "hub-a", "acct-a", bogus, AT)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Probe(ref msg) if msg.contains("not available")));
    }
    assert!(probe.consumed.lock().unwrap().is_empty());

    // Two distinct valid credit IDs on the same account run sequentially and both succeed.
    let first = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-session", AT)
                .await
        }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), probe.started.notified())
        .await
        .expect("cold-start hub redemption must fetch snapshot and reach probe.consume (Z09)");
    let second = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-weekly", AT)
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(*probe.consumed.lock().unwrap(), vec!["credit-session"]);
    probe.release.notify_one();

    let (r1, r2) = tokio::join!(first, second);
    assert_eq!(json!(r1.unwrap().unwrap())["outcome"], "reset");
    assert_eq!(json!(r2.unwrap().unwrap())["outcome"], "reset");
    assert_eq!(
        *probe.consumed.lock().unwrap(),
        vec!["credit-session", "credit-weekly"]
    );
}

#[tokio::test(start_paused = true)]
async fn slow_cooldown_clear_past_15s_still_reports_reset_and_publishes_snapshot() {
    struct SlowCooldownProbe {
        reads: AtomicUsize,
    }
    impl LimitSourceProbe for SlowCooldownProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                let n = self.reads.fetch_add(1, Ordering::SeqCst);
                let credits = if n == 0 {
                    json!({ "availableCount": 1, "nextCreditId": "credit-slow" })
                } else {
                    json!(null)
                };
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "claudeAgent",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": credits
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            Box::pin(async {
                // Simulates auth-files + redeem + a reset-quota call hitting hub.rs's 15s timeout.
                tokio::time::sleep(std::time::Duration::from_secs(18)).await;
                Ok(serde_json::from_value(json!({
                    "outcome": "reset",
                    "warning": "Reset applied, but the hub cooldown could not be cleared."
                }))
                .unwrap())
            })
        }
    }
    let probe = Arc::new(SlowCooldownProbe {
        reads: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let cfg = config("hub-a", "https://hub-a.invalid");
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();
    let result = sources
        .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-slow", AT)
        .await
        .unwrap();
    let v = json!(result);
    assert_eq!(v["outcome"], "reset");
    assert!(v["warning"].as_str().is_some());
    // Snapshot was refreshed and published after the slow cooldown clear.
    assert_eq!(probe.reads.load(Ordering::SeqCst), 2);
    assert!(
        sources.current()[0].accounts[0]
            .usage_limits
            .reset_credits
            .as_ref()
            .and_then(Option::as_ref)
            .is_none()
    );
}

#[tokio::test]
async fn cold_start_hub_redemption_fetches_snapshot_before_consuming() {
    struct ColdProbe {
        reads: AtomicUsize,
        consumes: AtomicUsize,
    }
    impl LimitSourceProbe for ColdProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                self.reads.fetch_add(1, Ordering::SeqCst);
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-cold" }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            self.consumes.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap()) })
        }
    }
    let probe = Arc::new(ColdProbe {
        reads: AtomicUsize::new(0),
        consumes: AtomicUsize::new(0),
    });
    let sources = UsageLimitSources::new(probe.clone());
    let cfg = config("hub-a", "https://hub-a.invalid");
    // No prior refresh(): cold-start redemption must fetch snapshot first (kills Z09 immediately).
    let res = sources
        .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-cold", AT)
        .await
        .expect("Z09: cold-start hub redemption must succeed after initial snapshot read");
    assert_eq!(json!(res)["outcome"], "reset");
    assert_eq!(probe.reads.load(Ordering::SeqCst), 2);
    assert_eq!(probe.consumes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn cancelled_queued_hub_redemption_and_shutdown_send_zero_extra_consumes() {
    struct GatedHubProbe {
        consumed: std::sync::Mutex<Vec<String>>,
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
    }
    impl LimitSourceProbe for GatedHubProbe {
        fn accounts<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
            Box::pin(async {
                Ok(vec![
                    serde_json::from_value(json!({
                        "id": "acct-a",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-a" }
                        }
                    }))
                    .unwrap(),
                    serde_json::from_value(json!({
                        "id": "acct-b",
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": { "availableCount": 1, "nextCreditId": "credit-b" }
                        }
                    }))
                    .unwrap(),
                ])
            })
        }
        fn consume<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            account_id: &'a str,
            _: &'a str,
        ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
            let account = account_id.to_owned();
            Box::pin(async move {
                self.consumed.lock().unwrap().push(account.clone());
                if account == "acct-a" {
                    self.started.notify_one();
                    self.release.notified().await;
                }
                Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
            })
        }
    }

    // Finding 2: cancelled queued hub redemption sends 0 upstream consumes.
    {
        let probe = Arc::new(GatedHubProbe {
            consumed: std::sync::Mutex::new(vec![]),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let sources = Arc::new(UsageLimitSources::new(probe.clone()));
        let cfg = config("hub-a", "https://hub-a.invalid");
        sources
            .refresh(std::slice::from_ref(&cfg), AT)
            .await
            .unwrap();

        let first = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-a", AT)
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), probe.started.notified())
            .await
            .unwrap();

        let queued = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub-a", "acct-b", "credit-b", AT)
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        queued.abort();
        assert!(queued.await.unwrap_err().is_cancelled());

        probe.release.notify_one();
        assert_eq!(json!(first.await.unwrap().unwrap())["outcome"], "reset");
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert_eq!(
            *probe.consumed.lock().unwrap(),
            vec!["acct-a".to_owned()],
            "Finding 2: cancelled queued hub redemption must not execute after lock release"
        );
    }

    // Finding 4: shutdown() cancels queued hub tasks immediately and aborts stuck in-flight ones.
    {
        let probe = Arc::new(GatedHubProbe {
            consumed: std::sync::Mutex::new(vec![]),
            started: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        let sources = Arc::new(UsageLimitSources::new(probe.clone()));
        let cfg = config("hub-a", "https://hub-a.invalid");
        sources
            .refresh(std::slice::from_ref(&cfg), AT)
            .await
            .unwrap();

        let first = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub-a", "acct-a", "credit-a", AT)
                    .await
            }
        });
        tokio::time::timeout(std::time::Duration::from_secs(5), probe.started.notified())
            .await
            .unwrap();

        let queued = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub-a", "acct-b", "credit-b", AT)
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;

        sources
            .shutdown(std::time::Duration::from_millis(150))
            .await;
        assert!(first.await.unwrap().is_err());
        assert!(queued.await.unwrap().is_err());
        probe.release.notify_one();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            *probe.consumed.lock().unwrap(),
            vec!["acct-a".to_owned()],
            "Finding 4: queued hub redemption must never run after shutdown() returns"
        );
    }
}

struct R4RaceHubProbe {
    a_consumes: AtomicUsize,
    b_consumes: AtomicUsize,
    a_started: tokio::sync::Notify,
    a_release: tokio::sync::Semaphore,
    b_release: tokio::sync::Semaphore,
    panic_next_consume: AtomicBool,
    consume_dropped: AtomicUsize,
}
struct R4DropFlag<'a>(&'a AtomicUsize);
impl Drop for R4DropFlag<'_> {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
impl LimitSourceProbe for R4RaceHubProbe {
    fn accounts<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, Vec<UsageLimitSourceAccount>> {
        Box::pin(async {
            Ok(["a", "b"]
                .iter()
                .map(|id| {
                    serde_json::from_value(json!({
                        "id": format!("acct-{id}"),
                        "driver": "codex",
                        "usageLimits": {
                            "checkedAt": AT,
                            "windows": [],
                            "resetCredits": {
                                "availableCount": 1,
                                "nextCreditId": format!("credit-{id}")
                            }
                        }
                    }))
                    .unwrap()
                })
                .collect())
        })
    }
    fn consume<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        account_id: &'a str,
        _: &'a str,
    ) -> ProbeFuture<'a, ProviderConsumeResetCreditResult> {
        let account = account_id.to_owned();
        Box::pin(async move {
            assert!(
                !self.panic_next_consume.swap(false, Ordering::SeqCst),
                "fake hub consume panicked"
            );
            let _flag = R4DropFlag(&self.consume_dropped);
            if account == "acct-a" {
                self.a_consumes.fetch_add(1, Ordering::SeqCst);
                self.a_started.notify_one();
                self.a_release.acquire().await.unwrap().forget();
            } else {
                self.b_consumes.fetch_add(1, Ordering::SeqCst);
                self.b_release.acquire().await.unwrap().forget();
            }
            Ok(serde_json::from_value(json!({"outcome":"reset"})).unwrap())
        })
    }
}

fn new_r4_race_hub_probe() -> Arc<R4RaceHubProbe> {
    Arc::new(R4RaceHubProbe {
        a_consumes: AtomicUsize::new(0),
        b_consumes: AtomicUsize::new(0),
        a_started: tokio::sync::Notify::new(),
        a_release: tokio::sync::Semaphore::new(0),
        b_release: tokio::sync::Semaphore::new(0),
        panic_next_consume: AtomicBool::new(false),
        consume_dropped: AtomicUsize::new(0),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_hub_cancel_then_repress_race_never_spuriously_aborts_or_double_sends() {
    let cfg = config("hub", "https://hub.invalid");
    let (mut ok, mut aborted, mut double, mut other) = (0usize, 0usize, 0usize, 0usize);
    for i in 0..300 {
        let probe = new_r4_race_hub_probe();
        let sources = Arc::new(UsageLimitSources::new(probe.clone()));
        sources
            .refresh(std::slice::from_ref(&cfg), AT)
            .await
            .unwrap();
        let a = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub", "acct-a", "credit-a", AT)
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), probe.a_started.notified())
            .await
            .unwrap();
        let b1 = tokio::spawn({
            let sources = sources.clone();
            let cfg = cfg.clone();
            async move {
                sources
                    .consume_reset_credit(&[cfg], "hub", "acct-b", "credit-b", AT)
                    .await
            }
        });
        for _ in 0..(i % 5) {
            tokio::task::yield_now().await;
        }
        b1.abort();
        for _ in 0..(i % 3) {
            tokio::task::yield_now().await;
        }
        probe.a_release.add_permits(1);

        // The abort may still be pending when B starts. Keep B's consume open until
        // the repress registers so it cannot legitimately start a second flight.
        let mut b2 = Box::pin(sources.consume_reset_credit(
            std::slice::from_ref(&cfg),
            "hub",
            "acct-b",
            "credit-b",
            AT,
        ));
        assert_redeem_pending(b2.as_mut());
        assert!(b1.await.unwrap_err().is_cancelled());
        probe.b_release.add_permits(2);
        a.await.unwrap().unwrap();
        let res = tokio::time::timeout(Duration::from_secs(5), b2)
            .await
            .unwrap();
        match (res.is_ok(), probe.b_consumes.load(Ordering::SeqCst)) {
            (true, 1) => ok += 1,
            (false, 0) => aborted += 1,
            (_, n) if n > 1 => double += 1,
            _ => other += 1,
        }
    }
    assert_eq!(double, 0, "hub credit must never be sent twice");
    assert_eq!(
        aborted, 0,
        "repress racing a cancelled queued hub redemption must never return spurious Aborted (ok={ok}, other={other})"
    );
    assert_eq!(other, 0, "unexpected repress outcome (ok={ok})");
    assert_eq!(ok, 300);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_hub_joiner_cancel_does_not_cancel_leaders_queued_redemption() {
    let cfg = config("hub", "https://hub.invalid");
    let probe = new_r4_race_hub_probe();
    let sources = Arc::new(UsageLimitSources::new(probe.clone()));
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();
    let a = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub", "acct-a", "credit-a", AT)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), probe.a_started.notified())
        .await
        .unwrap();
    let leader = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub", "acct-b", "credit-b", AT)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let joiner = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub", "acct-b", "credit-b", AT)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    joiner.abort();
    assert!(joiner.await.unwrap_err().is_cancelled());
    tokio::time::sleep(Duration::from_millis(30)).await;
    probe.b_release.add_permits(1);
    probe.a_release.add_permits(1);
    a.await.unwrap().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), leader)
        .await
        .unwrap()
        .unwrap();
    assert!(
        result.is_ok(),
        "F2g-hub: joiner cancellation must not count the leader's caller out"
    );
    assert_eq!(probe.b_consumes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_hub_started_post_survives_all_callers_cancelling_until_shutdown() {
    let cfg = config("hub", "https://hub.invalid");
    let probe = new_r4_race_hub_probe();
    let sources = Arc::new(UsageLimitSources::new(probe.clone()));
    sources
        .refresh(std::slice::from_ref(&cfg), AT)
        .await
        .unwrap();
    let a = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub", "acct-a", "credit-a", AT)
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), probe.a_started.notified())
        .await
        .unwrap();
    let a2 = tokio::spawn({
        let sources = sources.clone();
        let cfg = cfg.clone();
        async move {
            sources
                .consume_reset_credit(&[cfg], "hub", "acct-a", "credit-a", AT)
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    a.abort();
    a2.abort();
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(
        probe.consume_dropped.load(Ordering::SeqCst),
        0,
        "started hub POST must survive all callers cancelling"
    );
    sources.shutdown(Duration::from_millis(150)).await;
    assert_eq!(
        probe.consume_dropped.load(Ordering::SeqCst),
        1,
        "stuck hub POST must be aborted after shutdown grace"
    );
}

fn assert_redeem_pending(redeem: Pin<&mut impl Future>) {
    assert!(
        redeem
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
}

#[tokio::test]
async fn hub_repress_joins_started_flight_after_all_callers_leave() {
    let configs = [config("hub", "https://hub.invalid")];
    let probe = new_r4_race_hub_probe();
    let sources = UsageLimitSources::new(probe.clone());
    sources.refresh(&configs, AT).await.unwrap();
    let press = || sources.consume_reset_credit(&configs, "hub", "acct-a", "credit-a", AT);

    let mut first = Box::pin(press());
    assert_redeem_pending(first.as_mut());
    tokio::time::timeout(Duration::from_secs(5), probe.a_started.notified())
        .await
        .unwrap();
    let mut joiner = Box::pin(press());
    assert_redeem_pending(joiner.as_mut());
    drop(first);
    drop(joiner);

    let mut repress = Box::pin(press());
    assert_redeem_pending(repress.as_mut());
    probe.a_release.add_permits(2);
    let result = tokio::time::timeout(Duration::from_secs(5), repress)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.outcome, Outcome::AlreadyRedeemed);
    assert_eq!(probe.a_consumes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn hub_panicking_consume_releases_the_flight_for_a_retry() {
    let configs = [config("hub", "https://hub.invalid")];
    let probe = new_r4_race_hub_probe();
    let sources = UsageLimitSources::new(probe.clone());
    sources.refresh(&configs, AT).await.unwrap();
    let press = || sources.consume_reset_credit(&configs, "hub", "acct-b", "credit-b", AT);

    probe.panic_next_consume.store(true, Ordering::SeqCst);
    let first = tokio::time::timeout(Duration::from_secs(5), press())
        .await
        .unwrap();
    assert!(first.is_err(), "the caller must see the detached task fail");

    probe.b_release.add_permits(2);
    for _ in 0..2 {
        let result = tokio::time::timeout(Duration::from_secs(5), press())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, Outcome::Reset);
    }
    assert_eq!(probe.b_consumes.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn hub_cancel_at_each_poll_depth_leaves_the_credit_redeemable() {
    for depth in 0..14 {
        let configs = [config("hub", "https://hub.invalid")];
        let probe = new_r4_race_hub_probe();
        let sources = UsageLimitSources::new(probe.clone());
        sources.refresh(&configs, AT).await.unwrap();
        let press = || sources.consume_reset_credit(&configs, "hub", "acct-b", "credit-b", AT);

        let mut first = Box::pin(press());
        assert_redeem_pending(first.as_mut());
        for _ in 0..depth {
            tokio::task::yield_now().await;
        }
        drop(first);
        // This test runs on one thread, so the task cannot start another consume
        // between reading the counter and polling the repress.
        let expected = match probe.b_consumes.load(Ordering::SeqCst) {
            0 => Outcome::Reset,
            1 => Outcome::AlreadyRedeemed,
            count => panic!("one caller started {count} consumes"),
        };
        let mut repress = Box::pin(press());
        assert_redeem_pending(repress.as_mut());
        probe.b_release.add_permits(2);
        let result = tokio::time::timeout(Duration::from_secs(5), repress)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, expected, "after {depth} scheduler yields");
        assert_eq!(probe.b_consumes.load(Ordering::SeqCst), 1);
    }
}
