#![allow(clippy::unwrap_used)]
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Arc};
use t3_contracts::provider_usage_limits::ProviderConsumeResetCreditOutcome as Outcome;
use t3_provider::{environment::Platform, reset_credits::*, sensitive::*, transport::*};
use tokio::sync::Mutex;
struct Clock;
impl ProviderClock for Clock {
    fn now_ms(&self) -> i64 {
        1_800_000_000_000
    }
}
#[test]
fn usable_claude_grants_keep_native_grouping_order_expiries_and_next_grant_eligibility() {
    let block = json!({"eligible":true,"next_grant_id":"session-a","grants":[{"id":"session-a","resets_left":2,"usable_now":true,"clears":["five_hour"],"ends_at":"2028-01-01T00:00:00+00:00"},{"id":"session-b","resets_left":3,"usable_now":true,"type":"session"},{"id":"weekly","resets_left":4,"usable_now":true,"clears":["seven_day"]},{"id":"fable","resets_left":1,"usable_now":true,"gives_back_weekly":true},{"id":"expired","resets_left":100,"usable_now":true,"ends_at":"2020-01-01T00:00:00Z"},{"id":"paused","resets_left":100,"usable_now":true,"paused":true},{"id":"unknown","resets_left":100},{"id":"bad","resets_left":100,"usable_now":true,"ends_at":"2028-02-31T00:00:00Z"}]});
    let credits = serde_json::to_value(claude_credits(&block, 1_800_000_000_000).unwrap()).unwrap();
    assert_eq!(credits["availableCount"], 10);
    assert_eq!(credits["nextExpiresAt"], "2028-01-01T00:00:00.000Z");
    assert_eq!(credits["options"][0]["availableCount"], 5);
    assert_eq!(credits["options"][1]["label"], "Weekly reset");
    assert_eq!(credits["options"][2]["label"], "Fable reset");
    let mut missing = block.clone();
    missing["next_grant_id"] = json!("not-live");
    let credits =
        serde_json::to_value(claude_credits(&missing, 1_800_000_000_000).unwrap()).unwrap();
    assert_eq!(credits["availableCount"], 0);
    assert!(credits.get("options").is_none());
    assert!(claude_credits(&json!({"eligible":false}), 0).is_none());
}
#[test]
fn panicking_abort_error_clone_leaves_coordinator_usable() {
    use std::{sync::mpsc, thread, time::Duration};

    #[derive(Debug)]
    struct AbortError {
        panic_on_clone: bool,
    }

    impl Clone for AbortError {
        fn clone(&self) -> Self {
            assert!(!self.panic_on_clone, "abort error clone panicked");
            Self {
                panic_on_clone: false,
            }
        }
    }

    async fn press(
        coordinator: &ResetCreditCoordinator,
        panic_on_clone: bool,
    ) -> Result<Outcome, AbortError> {
        coordinator
            .redeem(
                "account",
                "credit",
                |_| async { Ok(Outcome::Reset) },
                |_| true,
                AbortError { panic_on_clone },
            )
            .await
    }

    // A self-deadlocked poll pins the runtime thread, so use an independent watchdog.
    let (done, completed) = mpsc::channel();
    let worker = thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let coordinator = Arc::new(ResetCreditCoordinator::default());
            let first = tokio::spawn({
                let coordinator = coordinator.clone();
                async move { press(&coordinator, true).await }
            })
            .await;
            assert!(first.unwrap_err().is_panic());
            assert_eq!(press(&coordinator, false).await.unwrap(), Outcome::Reset);
            coordinator.shutdown(Duration::ZERO).await;
        });
        done.send(()).unwrap();
    });
    completed
        .recv_timeout(Duration::from_secs(5))
        .expect("coordinator must finish after the abort error clone panics");
    worker.join().unwrap();
}

#[tokio::test]
async fn unsettled_redemptions_and_timeouts_reuse_the_same_account_idempotency_key() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));

    // Unconfirmed (unsettled) retains the idempotency key.
    let result = coordinator
        .redeem(
            "account",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Err::<Outcome, _>(ClaudeResetError::Unconfirmed)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await;
    assert_eq!(result.unwrap_err(), ClaudeResetError::Unconfirmed);

    // RequestFailed (unsettled — N05) also retains the idempotency key.
    let result = coordinator
        .redeem(
            "account",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Err::<Outcome, _>(ClaudeResetError::RequestFailed)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await;
    assert_eq!(result.unwrap_err(), ClaudeResetError::RequestFailed);

    // Bounded timeout on the detached task also retains the idempotency key.
    let result = coordinator
        .redeem_with_timeout(
            "account",
            "grant-1",
            std::time::Duration::from_millis(25),
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    std::future::pending::<Result<Outcome, ClaudeResetError>>().await
                }
            },
            ClaudeResetError::settled,
            |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
            ClaudeResetError::Unconfirmed,
        )
        .await;
    assert_eq!(result.unwrap_err(), ClaudeResetError::Unconfirmed);

    // Succeeding clears the key; subsequent settled failure gets a fresh key and clears it too.
    coordinator
        .redeem(
            "account",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Ok::<_, ClaudeResetError>(Outcome::Reset)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await
        .unwrap();

    coordinator
        .redeem(
            "account",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Err::<Outcome, _>(ClaudeResetError::CoolingDown)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await
        .unwrap_err();

    coordinator
        .redeem(
            "account",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Ok::<_, ClaudeResetError>(Outcome::NoCredit)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await
        .unwrap();

    let recorded = keys.lock().await;
    assert_eq!(recorded.len(), 6);
    assert_eq!(recorded[0], recorded[1], "RequestFailed must reuse key");
    assert_eq!(recorded[1], recorded[2], "timeout must reuse key");
    assert_eq!(
        recorded[2], recorded[3],
        "retry after timeout must reuse key"
    );
    assert_ne!(recorded[3], recorded[4], "Ok must clear key");
    assert_ne!(recorded[4], recorded[5], "settled error must clear key");
}
struct Http {
    calls: Mutex<Vec<HttpRequest>>,
    replies: Mutex<VecDeque<HttpResponse>>,
}
#[async_trait]
impl HttpTransport for Http {
    async fn send(&self, request: HttpRequest) -> ServiceResult<HttpResponse> {
        self.calls.lock().await.push(request);
        Ok(self.replies.lock().await.pop_front().unwrap())
    }
}
#[tokio::test]
async fn claude_reset_client_uses_recorded_responses_explicit_files_and_private_headers() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".credentials.json"),
        json!({"claudeAiOauth":{"accessToken":"secret-claude-oauth"}}).to_string(),
    )
    .unwrap();
    let account = directory.path().join(".claude.json");
    std::fs::write(
        &account,
        json!({"oauthAccount":{"organizationUuid":"org/value"}}).to_string(),
    )
    .unwrap();
    let http=Arc::new(Http {calls:Mutex::new(vec![]),replies:Mutex::new(vec![HttpResponse {status:200,body:Sensitive::new(json!({"cedar_ember":{"eligible":true,"next_grant_id":"grant","grants":[{"id":"grant","resets_left":1,"usable_now":true}]}}))},HttpResponse {status:200,body:Sensitive::new(json!({"result":"reset"}))},HttpResponse {status:429,body:Sensitive::new(json!({"error":"secret-claude-oauth"}))}].into())});
    let client = ClaudeResetClient {
        http: http.clone(),
        clock: Arc::new(Clock),
        platform: Platform::Windows,
    };
    assert_eq!(
        client
            .read(directory.path(), "2.1.301")
            .await
            .unwrap()
            .available_count,
        1
    );
    assert_eq!(
        client
            .consume(directory.path(), &account, "2.1.301", "grant", "request")
            .await
            .unwrap(),
        Outcome::Reset
    );
    let error = client
        .consume(directory.path(), &account, "2.1.301", "grant", "request")
        .await
        .unwrap_err();
    assert_eq!(error, ClaudeResetError::RateLimited);
    assert!(!format!("{error:?} {error}").contains("secret-claude-oauth"));
    let calls = http.calls.lock().await;
    assert_eq!(
        calls[1].url,
        "https://api.anthropic.com/api/organizations/org%2Fvalue/reset_rate_limits"
    );
    assert_eq!(
        calls[1].headers["authorization"].expose(),
        "Bearer secret-claude-oauth"
    );
    assert_eq!(
        serde_json::from_str::<Value>(calls[1].body.as_ref().unwrap().expose()).unwrap(),
        json!({"program":"cedar_ember","grant_id":"grant","request_id":"request"})
    );
    assert!(!format!("{:?}", calls[1]).contains("secret-claude-oauth"));
}

struct RawHttp {
    calls: Mutex<Vec<HttpRequest>>,
    replies: Mutex<VecDeque<RawHttpResponse>>,
}
#[async_trait]
impl HttpTransport for RawHttp {
    async fn send(&self, _request: HttpRequest) -> ServiceResult<HttpResponse> {
        unreachable!("ClaudeResetClient uses raw()")
    }
    async fn raw(&self, request: HttpRequest) -> ServiceResult<RawHttpResponse> {
        self.calls.lock().await.push(request);
        Ok(self.replies.lock().await.pop_front().unwrap())
    }
}

#[tokio::test]
async fn refuses_hostile_oversized_deeply_nested_and_wrong_org_upstream_responses() {
    let canary = "canary-secret-token-9f8e7d6c";
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".credentials.json"),
        json!({"claudeAiOauth":{"accessToken":canary}}).to_string(),
    )
    .unwrap();
    let account = directory.path().join(".claude.json");
    std::fs::write(
        &account,
        json!({"oauthAccount":{"organizationUuid":"org-actual"}}).to_string(),
    )
    .unwrap();

    // 1. Oversized (> 1 MiB) valid JSON body on read and consume.
    let huge_read = format!(
        r#"{{"cedar_ember":{{"eligible":true,"next_grant_id":"g-0","grants":[{{"id":"g-0","resets_left":1,"usable_now":true}}]}},"pad":"{}"}}"#,
        "a".repeat((1024 * 1024) + 16)
    )
    .into_bytes();
    let huge_consume = format!(
        r#"{{"result":"reset","pad":"{}"}}"#,
        "a".repeat((1024 * 1024) + 16)
    )
    .into_bytes();
    // 2. Deeply nested JSON (> 32 levels) wrapping an otherwise valid cedar_ember payload.
    let deep = format!(
        r#"{{"cedar_ember":{{"eligible":true,"next_grant_id":"g-0","grants":[{{"id":"g-0","resets_left":1,"usable_now":true}}]}},"pad":{}{}}}"#,
        "[".repeat(40),
        "]".repeat(40)
    )
    .into_bytes();
    // 3. Hostile malformed result echoing the secret canary.
    let hostile = json!({"result": format!("unexpected-{canary}")})
        .to_string()
        .into_bytes();
    // 4. Too many grants (> 256).
    let many_grants = json!({
        "cedar_ember": {
            "eligible": true,
            "next_grant_id": "g-0",
            "grants": (0..300).map(|i| json!({"id": format!("g-{i}"), "resets_left": 1, "usable_now": true})).collect::<Vec<_>>()
        }
    })
    .to_string()
    .into_bytes();

    let http = Arc::new(RawHttp {
        calls: Mutex::new(vec![]),
        replies: Mutex::new(
            vec![
                RawHttpResponse {
                    status: 200,
                    content_type: None,
                    body: Sensitive::new(huge_read),
                },
                RawHttpResponse {
                    status: 200,
                    content_type: None,
                    body: Sensitive::new(deep),
                },
                RawHttpResponse {
                    status: 200,
                    content_type: None,
                    body: Sensitive::new(many_grants),
                },
                RawHttpResponse {
                    status: 200,
                    content_type: None,
                    body: Sensitive::new(huge_consume),
                },
                RawHttpResponse {
                    status: 200,
                    content_type: None,
                    body: Sensitive::new(hostile),
                },
            ]
            .into(),
        ),
    });
    let client = ClaudeResetClient {
        http: http.clone(),
        clock: Arc::new(Clock),
        platform: Platform::Windows,
    };

    // Wrong-org check refuses BEFORE any HTTP call.
    let err = client
        .consume_for_org(
            directory.path(),
            &account,
            "2.1.301",
            "grant",
            "req-1",
            Some("org-other"),
        )
        .await
        .unwrap_err();
    assert_eq!(err, ClaudeResetError::SignedOut);
    assert!(http.calls.lock().await.is_empty());

    // Oversized, deeply nested, and >256 grants on read all return None (refused).
    assert!(client.read(directory.path(), "2.1.301").await.is_none());
    assert!(client.read(directory.path(), "2.1.301").await.is_none());
    assert!(client.read(directory.path(), "2.1.301").await.is_none());

    // Oversized and hostile consume bodies return Unexpected and never leak the canary.
    for _ in 0..2 {
        let err = client
            .consume_for_org(
                directory.path(),
                &account,
                "2.1.301",
                "grant",
                "req-2",
                Some("org-actual"),
            )
            .await
            .unwrap_err();
        assert_eq!(err, ClaudeResetError::RequestFailed);
        assert!(!format!("{err:?} {err}").contains(canary));
    }
    let secret_token = Sensitive::new(canary.to_owned());
    assert!(!format!("{secret_token:?} {secret_token}").contains(canary));
    for call in http.calls.lock().await.iter() {
        assert!(!format!("{call:?}").contains(canary));
        assert!(!format!("{:?}", call.headers["authorization"]).contains(canary));
    }
}

#[tokio::test]
async fn concurrent_redeem_with_refresh_spends_at_most_one_credit() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let spends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let first = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            coordinator
                .redeem_with_refresh(
                    "acct-1",
                    "grant-1",
                    move |_key| async move {
                        spends.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        started.notify_one();
                        release.notified().await;
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    started.notified().await;
    let second = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        async move {
            coordinator
                .redeem_with_refresh(
                    "acct-1",
                    "grant-1",
                    move |_key| async move {
                        spends.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    tokio::task::yield_now().await;
    release.notify_one();
    let (r1, r2) = tokio::join!(first, second);
    assert_eq!(r1.unwrap().unwrap(), Outcome::Reset);
    assert_eq!(r2.unwrap().unwrap(), Outcome::AlreadyRedeemed);
    assert_eq!(spends.load(std::sync::atomic::Ordering::Relaxed), 1);
}

#[tokio::test]
async fn cancelled_first_caller_keeps_detached_task_and_waiter_never_sends_second_request() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let spends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let first = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            coordinator
                .redeem_with_refresh(
                    "acct-detach",
                    "grant-1",
                    move |_key| async move {
                        spends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    started.notified().await;

    let second = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        async move {
            coordinator
                .redeem_with_refresh(
                    "acct-detach",
                    "grant-1",
                    move |_key| async move {
                        spends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;

    // Abort the first caller mid-flight; the server-owned detached task must keep running.
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(spends.load(std::sync::atomic::Ordering::SeqCst), 1);

    release.notify_one();
    assert_eq!(second.await.unwrap().unwrap(), Outcome::AlreadyRedeemed);
    assert_eq!(spends.load(std::sync::atomic::Ordering::SeqCst), 1);
}

#[tokio::test]
async fn panicked_detached_task_fails_waiter_without_retrying_and_retains_key() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let spends = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let keys = Arc::new(Mutex::new(Vec::<String>::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let first = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        let keys = keys.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            coordinator
                .redeem(
                    "acct-panic",
                    "grant-1",
                    move |key| async move {
                        keys.lock().await.push(key);
                        spends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        started.notify_one();
                        release.notified().await;
                        panic!("simulated upstream task panic");
                    },
                    ClaudeResetError::settled,
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    started.notified().await;

    let second = tokio::spawn({
        let coordinator = coordinator.clone();
        let spends = spends.clone();
        async move {
            coordinator
                .redeem(
                    "acct-panic",
                    "grant-1",
                    move |_key| async move {
                        spends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    release.notify_one();

    let (r1, r2) = tokio::join!(first, second);
    assert_eq!(r1.unwrap().unwrap_err(), ClaudeResetError::Unconfirmed);
    assert_eq!(r2.unwrap().unwrap_err(), ClaudeResetError::Unconfirmed);
    assert_eq!(spends.load(std::sync::atomic::Ordering::SeqCst), 1);

    // Later explicit retry reuses the same idempotency key because the panicked task never settled.
    let retry = coordinator
        .redeem(
            "acct-panic",
            "grant-1",
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().await.push(key);
                    Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                }
            },
            ClaudeResetError::settled,
            ClaudeResetError::Unconfirmed,
        )
        .await;
    assert_eq!(retry.unwrap(), Outcome::Reset);
    let recorded = keys.lock().await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0], recorded[1]);
}

#[tokio::test]
async fn different_credits_on_same_account_queue_sequentially_instead_of_coalescing() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let first = tokio::spawn({
        let coordinator = coordinator.clone();
        let order = order.clone();
        let started = started.clone();
        let release = release.clone();
        async move {
            coordinator
                .redeem(
                    "acct-seq",
                    "grant-session",
                    move |_key| async move {
                        order.lock().await.push("session:start");
                        started.notify_one();
                        release.notified().await;
                        order.lock().await.push("session:end");
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    started.notified().await;

    let second = tokio::spawn({
        let coordinator = coordinator.clone();
        let order = order.clone();
        async move {
            coordinator
                .redeem(
                    "acct-seq",
                    "grant-weekly",
                    move |_key| async move {
                        order.lock().await.push("weekly:start");
                        Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                    },
                    ClaudeResetError::settled,
                    ClaudeResetError::Unconfirmed,
                )
                .await
        }
    });
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    // Weekly must not have started while session is still in flight.
    assert_eq!(*order.lock().await, vec!["session:start"]);
    release.notify_one();

    let (r1, r2) = tokio::join!(first, second);
    assert_eq!(r1.unwrap().unwrap(), Outcome::Reset);
    assert_eq!(r2.unwrap().unwrap(), Outcome::Reset);
    assert_eq!(
        *order.lock().await,
        vec!["session:start", "session:end", "weekly:start"]
    );
}

#[tokio::test]
async fn refuses_oversized_org_control_chars_clears_cap_node_cap_and_bad_grant_ids() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(
        directory.path().join(".credentials.json"),
        json!({"claudeAiOauth":{"accessToken":"secret-token"}}).to_string(),
    )
    .unwrap();
    let account = directory.path().join(".claude.json");

    // N07: clears array exceeding 64 entries is ignored by claude_credits.
    let too_many_clears = json!({
        "eligible": true,
        "next_grant_id": "g-clears",
        "grants": [{
            "id": "g-clears",
            "resets_left": 1,
            "usable_now": true,
            "clears": (0..65).map(|i| format!("limit_{i}")).collect::<Vec<_>>()
        }]
    });
    let parsed_clears = claude_credits(&too_many_clears, 1_800_000_000_000).unwrap();
    assert_eq!(parsed_clears.available_count, 0);

    // N09: invalid grant IDs in listing are filtered out.
    for bad_id in ["../traversal", "UPPERCASE", &"a".repeat(41)] {
        let block = json!({
            "eligible": true,
            "next_grant_id": bad_id,
            "grants": [{"id": bad_id, "resets_left": 1, "usable_now": true}]
        });
        let parsed = claude_credits(&block, 1_800_000_000_000).unwrap();
        assert_eq!(parsed.available_count, 0, "bad grant id {bad_id} leaked");
    }

    // N08: response exceeding 50,000 JSON nodes (under 1 MiB) is rejected by bounded_json.
    let many_nodes = format!(
        r#"{{"cedar_ember":{{"eligible":true,"next_grant_id":"g-0","grants":[{{"id":"g-0","resets_left":1,"usable_now":true}}]}},"pad":[{}]}}"#,
        "0,".repeat(50_005) + "0"
    )
    .into_bytes();
    assert!(many_nodes.len() < 1024 * 1024);
    let http = Arc::new(RawHttp {
        calls: Mutex::new(vec![]),
        replies: Mutex::new(
            vec![RawHttpResponse {
                status: 200,
                content_type: None,
                body: Sensitive::new(many_nodes),
            }]
            .into(),
        ),
    });
    let client = ClaudeResetClient {
        http: http.clone(),
        clock: Arc::new(Clock),
        platform: Platform::Linux,
    };
    assert!(client.read(directory.path(), "2.1.301").await.is_none());
    http.calls.lock().await.clear();

    // N10: consume rejects malformed grant IDs before any HTTP call.
    std::fs::write(
        &account,
        json!({"oauthAccount":{"organizationUuid":"org-ok"}}).to_string(),
    )
    .unwrap();
    for bad_grant in ["../x", "BAD", &"g".repeat(41)] {
        let err = client
            .consume(directory.path(), &account, "2.1.301", bad_grant, "req-1")
            .await
            .unwrap_err();
        assert_eq!(err, ClaudeResetError::MalformedCredit);
    }
    assert!(http.calls.lock().await.is_empty());

    // N06: consume rejects org UUID > 128 chars or containing control chars before any HTTP call.
    for bad_org in [
        "o".repeat(129),
        "org\r\ninjected".into(),
        "org\0null".into(),
    ] {
        std::fs::write(
            &account,
            json!({"oauthAccount":{"organizationUuid": bad_org}}).to_string(),
        )
        .unwrap();
        let err = client
            .consume(directory.path(), &account, "2.1.301", "grant-ok", "req-1")
            .await
            .unwrap_err();
        assert_eq!(err, ClaudeResetError::SignedOut);
    }
    assert!(http.calls.lock().await.is_empty());
}

#[tokio::test]
async fn reqwest_transport_raw_refuses_redirects_and_disallowed_methods() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target_addr = target.local_addr().unwrap();
    let target_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let target_task = tokio::spawn({
        let target_hits = target_hits.clone();
        async move {
            if let Ok((mut stream, _)) = target.accept().await {
                target_hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf).await;
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                    .await;
            }
        }
    });

    let redirector = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirector_addr = redirector.local_addr().unwrap();
    let redirector_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = redirector.accept().await {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let transport = ReqwestTransport::new().unwrap();
    let response = transport
        .raw(HttpRequest {
            method: "POST",
            url: format!("http://{redirector_addr}/reset"),
            headers: std::collections::BTreeMap::from([(
                "authorization".into(),
                Sensitive::new("Bearer secret-canary".into()),
            )]),
            body: Some(Sensitive::new("{}".into())),
        })
        .await
        .unwrap();
    assert_eq!(response.status, 307);
    assert_eq!(
        target_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "redirect target must never be contacted"
    );

    // Invalid HTTP method is refused before sending.
    let err = transport
        .raw(HttpRequest {
            method: "BAD METHOD",
            url: format!("http://{redirector_addr}/reset"),
            headers: std::collections::BTreeMap::new(),
            body: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, ServiceError::Response));

    redirector_task.abort();
    target_task.abort();
}

#[tokio::test]
async fn native_provider_cold_start_does_not_deadlock_and_guards_disabled_settled_and_refresh() {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use t3_provider::{
        catalog::Manifest,
        discovery::{Driver, VersionProbe},
        environment::Environment,
        instances::InstanceSpec,
        native_probe::{NativeProbe, ProbeLaunch},
        native_provider::{ExecutableProbe, NativeProvider, NativeProviderContext},
        service::{ProviderInstanceService, ResetCreditFailure},
    };

    struct TickClock(AtomicI64, AtomicBool);
    impl ProviderClock for TickClock {
        fn now_ms(&self) -> i64 {
            if self.1.load(Ordering::SeqCst) {
                self.0.load(Ordering::SeqCst)
            } else {
                self.0.fetch_add(1_000, Ordering::SeqCst)
            }
        }
    }
    struct StubExec;
    #[async_trait]
    impl ExecutableProbe for StubExec {
        async fn version(
            &self,
            _: Driver,
            binary: &str,
            _: &Environment,
            _: &std::path::Path,
        ) -> ServiceResult<VersionProbe> {
            Ok(VersionProbe {
                installed: true,
                version: Some("2.1.301".into()),
                status: t3_contracts::server::ServerProviderState::Ready,
                message: None,
                resolved_executable: Some(binary.into()),
            })
        }
    }
    struct StubProbe {
        codex_keys: Mutex<Vec<String>>,
        fail_codex: AtomicBool,
    }
    #[async_trait]
    impl NativeProbe for StubProbe {
        async fn codex(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            Ok(Sensitive::new(json!({
                "account": {"type": "chatgpt", "email": "me@example.com", "planType": "plus"},
                "rateLimits": {
                    "rateLimits": {
                        "primary": {"usedPercent": 100, "windowDurationMins": 300, "resetsAt": 1_893_456_000}
                    }
                },
                "models": []
            })))
        }
        async fn claude(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            Ok(Sensitive::new(json!({
                "initialize": {
                    "models": [],
                    "commands": [],
                    "account": {
                        "email": "me@example.com",
                        "organizationUuid": "org-1",
                        "subscriptionType": "max"
                    }
                },
                "workspaceId": "org-1",
                "usage": {
                    "rate_limits_available": true,
                    "rate_limits": {
                        "five_hour": {"utilization": 100, "resets_at": "2028-01-01T05:00:00.000Z"}
                    }
                }
            })))
        }
        async fn consume_codex_reset(&self, _: ProbeLaunch, key: String) -> ServiceResult<Outcome> {
            self.codex_keys.lock().await.push(key);
            if self.fail_codex.load(Ordering::SeqCst) {
                Err(ServiceError::Response)
            } else {
                Ok(Outcome::Reset)
            }
        }
    }
    struct ScriptedHttp {
        post_keys: Mutex<Vec<String>>,
        post_replies: Mutex<VecDeque<Value>>,
        get_count: AtomicUsize,
    }
    #[async_trait]
    impl HttpTransport for ScriptedHttp {
        async fn send(&self, _: HttpRequest) -> ServiceResult<HttpResponse> {
            unreachable!()
        }
        async fn raw(&self, request: HttpRequest) -> ServiceResult<RawHttpResponse> {
            if request.method == "GET" {
                self.get_count.fetch_add(1, Ordering::SeqCst);
                let body = json!({
                    "cedar_ember": {
                        "eligible": true,
                        "next_grant_id": "grant-1",
                        "grants": [{"id":"grant-1","resets_left":2,"usable_now":true,"type":"session"}]
                    }
                })
                .to_string()
                .into_bytes();
                return Ok(RawHttpResponse {
                    status: 200,
                    content_type: Some("application/json".into()),
                    body: Sensitive::new(body),
                });
            }
            let body: Value =
                serde_json::from_str(request.body.as_ref().unwrap().expose()).unwrap();
            self.post_keys
                .lock()
                .await
                .push(body["request_id"].as_str().unwrap().to_owned());
            let reply = self
                .post_replies
                .lock()
                .await
                .pop_front()
                .unwrap_or_else(|| json!({"result":"reset"}));
            Ok(RawHttpResponse {
                status: 200,
                content_type: Some("application/json".into()),
                body: Sensitive::new(reply.to_string().into_bytes()),
            })
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let claude_home = tmp.path().join(".claude");
    std::fs::create_dir_all(&claude_home).unwrap();
    std::fs::write(
        claude_home.join(".credentials.json"),
        json!({"claudeAiOauth":{"accessToken":"tok"}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join(".claude.json"),
        json!({"oauthAccount":{"organizationUuid":"org-1","emailAddress":"me@example.com"}})
            .to_string(),
    )
    .unwrap();

    let clock = Arc::new(TickClock(
        AtomicI64::new(1_800_000_000_000),
        AtomicBool::new(false),
    ));
    let probe = Arc::new(StubProbe {
        codex_keys: Mutex::new(vec![]),
        fail_codex: AtomicBool::new(true),
    });
    let http = Arc::new(ScriptedHttp {
        post_keys: Mutex::new(vec![]),
        post_replies: Mutex::new(
            vec![
                json!({"result":"reset"}),
                json!({"result":"cooldown"}),
                json!({"result":"unavailable"}),
                json!({"result":"reset"}),
            ]
            .into(),
        ),
        get_count: AtomicUsize::new(0),
    });
    let manifest = Arc::new(Manifest::bundled().unwrap());
    let ctx = NativeProviderContext {
        environment: Environment::default(),
        home: tmp.path().to_path_buf(),
        cwd: tmp.path().to_path_buf(),
        platform: Platform::Linux,
        managed_mcp: false,
        server_version: "0.0.1".into(),
    };

    // 1. Finding 6 (cold-start deadlock): calling consume_reset_credit with machine == None
    //    must complete promptly without self-deadlocking.
    let claude_spec = Arc::new(InstanceSpec {
        instance_id: "claude-cold".into(),
        driver: "claudeAgent".into(),
        display_name: Some("Claude".into()),
        accent_color: None,
        enabled: true,
        config: json!({}),
        variables: vec![],
    });
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let claude = NativeProvider::new(
        claude_spec,
        ctx.clone(),
        probe.clone(),
        Arc::new(StubExec),
        clock.clone(),
        manifest.clone(),
    )
    .with_reset_client(Arc::new(ClaudeResetClient {
        http: http.clone(),
        clock: clock.clone(),
        platform: Platform::Linux,
    }))
    .with_reset_coordinator(coordinator);

    let cold = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        claude.consume_reset_credit(None),
    )
    .await
    .expect("cold-start Claude redemption must not deadlock")
    .unwrap();
    assert_eq!(cold, Outcome::Reset);

    // 2. N03 (Claude settled vs unsettled wiring):
    //    - CoolingDown is settled -> next request gets a NEW request_id.
    //    - Unconfirmed is unsettled -> next request reuses the SAME request_id.
    let err_cool = claude
        .consume_reset_credit(Some("grant-1"))
        .await
        .unwrap_err();
    assert_eq!(
        err_cool,
        ResetCreditFailure::Claude(ClaudeResetError::CoolingDown)
    );
    let err_unconf = claude
        .consume_reset_credit(Some("grant-1"))
        .await
        .unwrap_err();
    assert_eq!(
        err_unconf,
        ResetCreditFailure::Claude(ClaudeResetError::Unconfirmed)
    );

    // 3. N24 (fresh-read confirmation): freeze clock and take a baseline snapshot so checked_at
    //    does not advance on the post-reset refresh -> must return ClaudeRefreshFailed.
    clock.1.store(true, Ordering::SeqCst);
    claude.invalidate_usage_cache().await.unwrap();
    claude.snapshot(None, true).await.unwrap();
    let err_refresh = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        claude.consume_reset_credit(Some("grant-1")),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(err_refresh, ResetCreditFailure::ClaudeRefreshFailed);

    let keys = http.post_keys.lock().await;
    assert_eq!(keys.len(), 4);
    assert_ne!(keys[0], keys[1], "Ok must clear key");
    assert_ne!(keys[1], keys[2], "settled CoolingDown must clear key (N03)");
    assert_eq!(keys[2], keys[3], "unsettled Unconfirmed must reuse key");

    // 4. N13b (disabled NativeProvider refuses without HTTP calls).
    let disabled_spec = Arc::new(InstanceSpec {
        instance_id: "claude-off".into(),
        driver: "claudeAgent".into(),
        display_name: Some("Claude Off".into()),
        accent_color: None,
        enabled: false,
        config: json!({}),
        variables: vec![],
    });
    let disabled = NativeProvider::new(
        disabled_spec,
        ctx.clone(),
        probe.clone(),
        Arc::new(StubExec),
        clock.clone(),
        manifest.clone(),
    )
    .with_reset_client(Arc::new(ClaudeResetClient {
        http: http.clone(),
        clock: clock.clone(),
        platform: Platform::Linux,
    }))
    .with_reset_coordinator(Arc::new(ResetCreditCoordinator::default()));
    assert_eq!(
        disabled.consume_reset_credit(None).await.unwrap_err(),
        ResetCreditFailure::Disabled
    );

    // 5. N04 (Codex unsettled failure retains idempotency key across retries).
    clock.1.store(false, Ordering::SeqCst);
    let codex_spec = Arc::new(InstanceSpec {
        instance_id: "codex-a".into(),
        driver: "codex".into(),
        display_name: Some("Codex".into()),
        accent_color: None,
        enabled: true,
        config: json!({}),
        variables: vec![],
    });
    let codex = NativeProvider::new(
        codex_spec,
        ctx,
        probe.clone(),
        Arc::new(StubExec),
        clock,
        manifest,
    )
    .with_reset_coordinator(Arc::new(ResetCreditCoordinator::default()));
    assert_eq!(
        codex.consume_reset_credit(None).await.unwrap_err(),
        ResetCreditFailure::CodexFailed
    );
    probe.fail_codex.store(false, Ordering::SeqCst);
    assert_eq!(
        codex.consume_reset_credit(None).await.unwrap(),
        Outcome::Reset
    );
    let codex_keys = probe.codex_keys.lock().await;
    assert_eq!(codex_keys.len(), 2);
    assert_eq!(
        codex_keys[0], codex_keys[1],
        "Codex failure must retain idempotency key (N04)"
    );
}

#[tokio::test]
async fn provider_service_refuses_disabled_cached_instance_and_publishes_on_ok_and_refresh_failure()
{
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use t3_contracts::{
        provider_instance::ProviderInstanceId,
        provider_usage_limits::{
            ProviderConsumeResetCreditInput, ProviderInstanceConsumeResetCreditInput,
        },
        server::ServerProvider,
    };
    use t3_provider::{
        auth::AuthService,
        catalog::Manifest,
        maintenance::MaintenanceAction,
        service::{
            CatalogRefresh, MaintenanceExecutor, ProviderInstanceService, ProviderService,
            ResetCreditFailure,
        },
    };

    struct NoopCatalog;
    #[async_trait]
    impl CatalogRefresh for NoopCatalog {
        async fn refresh(&self) -> ServiceResult<()> {
            Ok(())
        }
    }
    struct NoopExecutor;
    #[async_trait]
    impl MaintenanceExecutor for NoopExecutor {
        async fn execute(&self, _: MaintenanceAction) -> ServiceResult<()> {
            Ok(())
        }
    }

    struct MockInstance {
        id: ProviderInstanceId,
        snapshot: Mutex<ServerProvider>,
        consume_calls: AtomicUsize,
        fail_refresh: AtomicBool,
    }
    #[async_trait]
    impl ProviderInstanceService for MockInstance {
        fn instance_id(&self) -> &ProviderInstanceId {
            &self.id
        }
        async fn current_snapshot(&self) -> Option<ServerProvider> {
            Some(self.snapshot.lock().await.clone())
        }
        async fn snapshot(&self, _: Option<&str>, _: bool) -> ServiceResult<ServerProvider> {
            Ok(self.snapshot.lock().await.clone())
        }
        async fn consume_reset_credit(
            &self,
            _: Option<&str>,
        ) -> Result<Outcome, ResetCreditFailure> {
            self.consume_calls.fetch_add(1, Ordering::SeqCst);
            let mut snap = self.snapshot.lock().await;
            snap.usage_limits = Some(Some(
                serde_json::from_value(json!({
                    "checkedAt": format!("2026-06-20T00:00:0{}Z", self.consume_calls.load(Ordering::SeqCst)),
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":0}],
                    "resetCredits": null
                }))
                .unwrap(),
            ));
            if self.fail_refresh.load(Ordering::SeqCst) {
                Err(ResetCreditFailure::ClaudeRefreshFailed)
            } else {
                Ok(Outcome::Reset)
            }
        }
    }

    let make_snapshot = |id: &str, enabled: bool| -> ServerProvider {
        serde_json::from_value(json!({
            "instanceId": id,
            "driver": "claudeAgent",
            "enabled": enabled,
            "installed": true,
            "version": "2.1.301",
            "status": "ready",
            "auth": {"status": "authenticated"},
            "checkedAt": "2026-06-20T00:00:00Z",
            "models": [],
            "skills": [],
            "slashCommands": [],
            "usageLimits": {
                "checkedAt": "2026-06-20T00:00:00Z",
                "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
                "resetCredits": {"availableCount": 1, "nextCreditId": "grant-1"}
            }
        }))
        .unwrap()
    };

    let service = ProviderService::new(
        Arc::new(AuthService::default()),
        Arc::new(NoopExecutor),
        Arc::new(NoopCatalog),
        Arc::new(Clock),
        Arc::new(Manifest::bundled().unwrap()),
        "0.1.0".into(),
    );
    let mut updates = service.subscribe();

    // N13a: disabled cached instance is refused by ProviderService without invoking instance.
    let disabled = Arc::new(MockInstance {
        id: ProviderInstanceId("claude-disabled".into()),
        snapshot: Mutex::new(make_snapshot("claude-disabled", false)),
        consume_calls: AtomicUsize::new(0),
        fail_refresh: AtomicBool::new(false),
    });
    service.register(disabled.clone()).await;
    let err = service
        .consume_reset_credit(
            ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
                ProviderInstanceConsumeResetCreditInput {
                    instance_id: ProviderInstanceId("claude-disabled".into()),
                    credit_id: None,
                },
            ),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("disabled"));
    assert_eq!(disabled.consume_calls.load(Ordering::SeqCst), 0);

    // N16b + Finding 4: non-ManagedProvider instance (subscribe_snapshots() == None) publishes
    // via ProviderService on BOTH Ok(Reset) and Err(ClaudeRefreshFailed).
    let live = Arc::new(MockInstance {
        id: ProviderInstanceId("claude-live".into()),
        snapshot: Mutex::new(make_snapshot("claude-live", true)),
        consume_calls: AtomicUsize::new(0),
        fail_refresh: AtomicBool::new(false),
    });
    service.register(live.clone()).await;
    let _ = updates.borrow_and_update();

    let res = service
        .consume_reset_credit(
            ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
                ProviderInstanceConsumeResetCreditInput {
                    instance_id: ProviderInstanceId("claude-live".into()),
                    credit_id: None,
                },
            ),
        )
        .await
        .unwrap();
    assert_eq!(res.outcome, Outcome::Reset);
    assert!(
        updates.has_changed().unwrap(),
        "ProviderService must publish updated snapshot on Ok (N16b)"
    );
    let _ = updates.borrow_and_update();

    live.fail_refresh.store(true, Ordering::SeqCst);
    let err = service
        .consume_reset_credit(
            ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
                ProviderInstanceConsumeResetCreditInput {
                    instance_id: ProviderInstanceId("claude-live".into()),
                    credit_id: None,
                },
            ),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("could not confirm"));
    assert!(
        updates.has_changed().unwrap(),
        "ProviderService must also publish updated snapshot on ClaudeRefreshFailed (Finding 4)"
    );
}

#[tokio::test(start_paused = true)]
async fn coordinator_timeout_only_bounds_consume_and_preserves_key_on_consume_timeout() {
    use std::time::Duration;
    let coordinator = ResetCreditCoordinator::default();
    let keys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));

    // Finding 1: `timeout` wraps ONLY `consume`, NEVER `after`. A slow `after` (91s > 90s)
    // after a successful `consume` must still return `Ok(Outcome::Reset)`.
    let result: Result<Outcome, &'static str> = coordinator
        .redeem_with_timeout(
            "acct-slow-after",
            "grant-1",
            Duration::from_secs(90),
            {
                let keys = keys.clone();
                move |key| async move {
                    keys.lock().unwrap().push(key);
                    Ok(Outcome::Reset)
                }
            },
            |_| true,
            |outcome| async move {
                tokio::time::sleep(Duration::from_secs(91)).await;
                Ok(outcome)
            },
            "unconfirmed",
        )
        .await;
    assert_eq!(result, Ok(Outcome::Reset));
    assert_eq!(keys.lock().unwrap().len(), 1);

    // When `consume` itself times out, the idempotency key is retained EVEN if `settled` returns
    // `true` for the aborted error, so the retry reuses the exact same key.
    let timeout_keys = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let timed_out: Result<Outcome, &'static str> = coordinator
        .redeem_with_timeout(
            "acct-timeout",
            "grant-2",
            Duration::from_secs(90),
            {
                let timeout_keys = timeout_keys.clone();
                move |key| async move {
                    timeout_keys.lock().unwrap().push(key);
                    std::future::pending::<Result<Outcome, &'static str>>().await
                }
            },
            |_| true,
            |outcome| async move { Ok(outcome) },
            "unconfirmed",
        )
        .await;
    assert_eq!(timed_out, Err("unconfirmed"));

    let retry: Result<Outcome, &'static str> = coordinator
        .redeem_with_timeout(
            "acct-timeout",
            "grant-2",
            Duration::from_secs(90),
            {
                let timeout_keys = timeout_keys.clone();
                move |key| async move {
                    timeout_keys.lock().unwrap().push(key);
                    Ok(Outcome::Reset)
                }
            },
            |_| true,
            |outcome| async move { Ok(outcome) },
            "unconfirmed",
        )
        .await;
    assert_eq!(retry, Ok(Outcome::Reset));
    let recorded = timeout_keys.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(
        recorded[0], recorded[1],
        "consume timeout must retain idempotency key regardless of settled()"
    );
}

#[tokio::test]
async fn coordinator_cancelled_queued_redemption_sends_zero_upstream_calls() {
    use std::time::Duration;
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let a_started = Arc::new(tokio::sync::Notify::new());
    let a_release = Arc::new(tokio::sync::Notify::new());

    let task_a = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        let a_started = a_started.clone();
        let a_release = a_release.clone();
        async move {
            coordinator
                .redeem(
                    "acct-queue",
                    "grant-a",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-a".into());
                        a_started.notify_one();
                        a_release.notified().await;
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), a_started.notified())
        .await
        .unwrap();

    // Queue grant-b behind grant-a, then cancel caller B before grant-a completes.
    let task_b = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        async move {
            coordinator
                .redeem(
                    "acct-queue",
                    "grant-b",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-b".into());
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    task_b.abort();
    assert!(task_b.await.unwrap_err().is_cancelled());

    // Queue grant-c with TWO callers; cancel only one so grant-c still runs once for the remaining caller.
    let task_c1 = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        async move {
            coordinator
                .redeem(
                    "acct-queue",
                    "grant-c",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-c".into());
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    let task_c2 = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        async move {
            coordinator
                .redeem(
                    "acct-queue",
                    "grant-c",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-c-dup".into());
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    task_c1.abort();
    assert!(task_c1.await.unwrap_err().is_cancelled());

    a_release.notify_one();
    assert_eq!(task_a.await.unwrap(), Ok(Outcome::Reset));
    assert_eq!(task_c2.await.unwrap(), Ok(Outcome::AlreadyRedeemed));
    assert_eq!(
        *sent.lock().unwrap(),
        vec!["grant-a".to_owned(), "grant-c".to_owned()],
        "Finding 2: cancelled queued grant-b must not send; grant-c with live waiter still runs once"
    );
}

#[tokio::test]
async fn coordinator_shutdown_cancels_queued_and_aborts_stuck_in_flight_after_grace() {
    use std::time::Duration;
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let sent = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let a_started = Arc::new(tokio::sync::Notify::new());
    let a_release = Arc::new(tokio::sync::Notify::new());

    let task_a = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        let a_started = a_started.clone();
        let a_release = a_release.clone();
        async move {
            coordinator
                .redeem(
                    "acct-shutdown",
                    "grant-a",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-a".into());
                        a_started.notify_one();
                        a_release.notified().await;
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), a_started.notified())
        .await
        .unwrap();

    let task_b = tokio::spawn({
        let coordinator = coordinator.clone();
        let sent = sent.clone();
        async move {
            coordinator
                .redeem(
                    "acct-shutdown",
                    "grant-b",
                    move |_| async move {
                        sent.lock().unwrap().push("grant-b".into());
                        Ok::<Outcome, &'static str>(Outcome::Reset)
                    },
                    |_| true,
                    "aborted",
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(30)).await;

    let started_at = std::time::Instant::now();
    coordinator.shutdown(Duration::from_millis(150)).await;
    assert!(
        started_at.elapsed() < Duration::from_secs(2),
        "shutdown must complete within bounded grace"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), task_a)
            .await
            .expect("shutdown must abort the in-flight consume")
            .unwrap(),
        Err("aborted")
    );
    assert_eq!(task_b.await.unwrap(), Err("aborted"));

    // Releasing gate after shutdown must never allow grant-b to run.
    a_release.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(*sent.lock().unwrap(), vec!["grant-a".to_owned()]);

    // New redemptions after shutdown are refused immediately with zero upstream calls.
    let after_shutdown = coordinator
        .redeem(
            "acct-shutdown",
            "grant-c",
            {
                let sent = sent.clone();
                move |_| async move {
                    sent.lock().unwrap().push("grant-c".into());
                    Ok::<Outcome, &'static str>(Outcome::Reset)
                }
            },
            |_| true,
            "aborted",
        )
        .await;
    assert_eq!(after_shutdown, Err("aborted"));
    assert_eq!(*sent.lock().unwrap(), vec!["grant-a".to_owned()]);
}

#[tokio::test(start_paused = true)]
async fn codex_unconfirmed_usage_failure_and_slow_refresh_clear_stale_credits() {
    use std::{
        sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
        time::Duration,
    };
    use t3_provider::{
        catalog::Manifest,
        discovery::{Driver, VersionProbe},
        environment::Environment,
        instances::InstanceSpec,
        native_probe::{NativeProbe, ProbeLaunch},
        native_provider::{ExecutableProbe, NativeProvider, NativeProviderContext},
        service::{ProviderInstanceService, ResetCreditFailure},
    };

    struct TickClock(AtomicI64);
    impl ProviderClock for TickClock {
        fn now_ms(&self) -> i64 {
            self.0.fetch_add(1_000, Ordering::SeqCst)
        }
    }
    struct CodexExec;
    #[async_trait]
    impl ExecutableProbe for CodexExec {
        async fn version(
            &self,
            _: Driver,
            binary: &str,
            _: &Environment,
            _: &std::path::Path,
        ) -> ServiceResult<VersionProbe> {
            Ok(VersionProbe {
                installed: true,
                version: Some("0.200.0".into()),
                status: t3_contracts::server::ServerProviderState::Ready,
                message: None,
                resolved_executable: Some(binary.into()),
            })
        }
    }
    #[derive(Default)]
    struct CodexProbe {
        redeemed: AtomicBool,
        drop_usage_after: AtomicBool,
        slow_after_ms: AtomicU64,
        keys: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl NativeProbe for CodexProbe {
        async fn codex(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            let redeemed = self.redeemed.load(Ordering::SeqCst);
            if redeemed {
                tokio::time::sleep(Duration::from_millis(
                    self.slow_after_ms.load(Ordering::SeqCst),
                ))
                .await;
            }
            let mut raw = json!({
                "account": {"type": "chatgpt", "email": "me@example.invalid", "planType": "plus"},
                "nativeUsage": true,
                "rateLimits": {
                    "rateLimits": {"primary": {"usedPercent": if redeemed {0} else {100}, "windowDurationMins": 300, "resetsAt": 1_893_456_000}},
                    "rateLimitResetCredits": {"availableCount": if redeemed {1} else {2}}
                },
                "models": []
            });
            if redeemed && self.drop_usage_after.load(Ordering::SeqCst) {
                raw.as_object_mut().unwrap().remove("rateLimits");
            }
            Ok(Sensitive::new(raw))
        }
        async fn claude(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            Err(ServiceError::Unavailable)
        }
        async fn consume_codex_reset(&self, _: ProbeLaunch, key: String) -> ServiceResult<Outcome> {
            self.keys.lock().unwrap().push(key);
            self.redeemed.store(true, Ordering::SeqCst);
            Ok(Outcome::Reset)
        }
    }

    for (label, drop_usage, slow_ms) in [
        ("CODEX-STALE", true, 0u64),
        ("CODEX-SLOW", true, 23_000),
        ("CODEX-SLOW-OK", false, 95_000),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let probe = Arc::new(CodexProbe::default());
        let codex = NativeProvider::new(
            Arc::new(InstanceSpec {
                instance_id: "codex-a".into(),
                driver: "codex".into(),
                display_name: Some("Codex".into()),
                accent_color: None,
                enabled: true,
                config: json!({}),
                variables: vec![],
            }),
            NativeProviderContext {
                environment: Environment::default(),
                home: tmp.path().to_path_buf(),
                cwd: tmp.path().to_path_buf(),
                platform: Platform::Linux,
                managed_mcp: false,
                server_version: "0.0.1".into(),
            },
            probe.clone(),
            Arc::new(CodexExec),
            Arc::new(TickClock(AtomicI64::new(1_800_000_000_000))),
            Arc::new(Manifest::bundled().unwrap()),
        )
        .with_reset_coordinator(Arc::new(ResetCreditCoordinator::default()));

        let mut reset_sub = codex.subscribe_reset_snapshots().unwrap();
        codex.snapshot(None, false).await.unwrap();
        probe.drop_usage_after.store(drop_usage, Ordering::SeqCst);
        probe.slow_after_ms.store(slow_ms, Ordering::SeqCst);

        let t = tokio::time::Instant::now();
        let first = codex.consume_reset_credit(None).await;
        assert_eq!(
            first,
            Err(ResetCreditFailure::CodexRefreshFailed),
            "{label}: spent credit with unconfirmed/slow refresh must return CodexRefreshFailed, never CodexFailed"
        );
        assert!(
            t.elapsed() < Duration::from_secs(80),
            "{label}: refresh must stop at its own 60s deadline, elapsed {:?}",
            t.elapsed()
        );
        let stored = codex.current_snapshot().await.unwrap();
        let credits = stored
            .usage_limits
            .as_ref()
            .and_then(Option::as_ref)
            .and_then(|u| u.reset_credits.as_ref())
            .and_then(Option::as_ref);
        assert!(
            credits.is_none(),
            "{label}: Z01 / Finding 3 must unconditionally clear stale reset_credits after unconfirmed Reset, got {credits:?}"
        );
        assert!(
            reset_sub.has_changed().unwrap(),
            "{label}: reset_updates channel must publish cleared snapshot"
        );
        let pushed = reset_sub.borrow_and_update().clone().unwrap();
        assert!(
            pushed
                .usage_limits
                .as_ref()
                .and_then(Option::as_ref)
                .and_then(|u| u.reset_credits.as_ref())
                .and_then(Option::as_ref)
                .is_none(),
            "{label}: published reset snapshot must also have cleared reset_credits"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn claude_unconfirmed_usage_read_failure_clears_stale_credits_and_blocks_second_spend() {
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
    use t3_provider::{
        catalog::Manifest,
        discovery::{Driver, VersionProbe},
        environment::Environment,
        instances::InstanceSpec,
        native_probe::{NativeProbe, ProbeLaunch},
        native_provider::{ExecutableProbe, NativeProvider, NativeProviderContext},
        service::{ProviderInstanceService, ResetCreditFailure},
    };

    struct TickClock(AtomicI64);
    impl ProviderClock for TickClock {
        fn now_ms(&self) -> i64 {
            self.0.fetch_add(1_000, Ordering::SeqCst)
        }
    }
    struct ClaudeExec;
    #[async_trait]
    impl ExecutableProbe for ClaudeExec {
        async fn version(
            &self,
            _: Driver,
            binary: &str,
            _: &Environment,
            _: &std::path::Path,
        ) -> ServiceResult<VersionProbe> {
            Ok(VersionProbe {
                installed: true,
                version: Some("2.1.301".into()),
                status: t3_contracts::server::ServerProviderState::Ready,
                message: None,
                resolved_executable: Some(binary.into()),
            })
        }
    }
    struct SharedClaudeProbe(Arc<AtomicBool>);
    #[async_trait]
    impl NativeProbe for SharedClaudeProbe {
        async fn codex(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            Err(ServiceError::Unavailable)
        }
        async fn claude(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            let mut raw = json!({
                "initialize": {
                    "account": {"email": "a@example.invalid", "subscriptionType": "max", "organizationUuid": "org-a"},
                    "models": [],
                    "commands": []
                },
                "workspaceId": "org-a",
                "usageCheckedAt": "2026-06-20T00:00:00.000Z"
            });
            if !self.0.load(Ordering::SeqCst) {
                raw["usage"] = json!({
                    "rate_limits_available": true,
                    "rate_limits": {
                        "five_hour": {"utilization": 100, "resets_at": "2026-06-20T05:00:00Z"}
                    }
                });
            }
            Ok(Sensitive::new(raw))
        }
    }
    struct ClaudeHttp {
        redeemed: Arc<AtomicBool>,
        posts: AtomicUsize,
    }
    #[async_trait]
    impl HttpTransport for ClaudeHttp {
        async fn send(&self, request: HttpRequest) -> ServiceResult<HttpResponse> {
            if request.method == "POST" {
                self.posts.fetch_add(1, Ordering::SeqCst);
                self.redeemed.store(true, Ordering::SeqCst);
                Ok(HttpResponse {
                    status: 200,
                    body: Sensitive::new(json!({"result": "reset"})),
                })
            } else {
                Ok(HttpResponse {
                    status: 200,
                    body: Sensitive::new(json!({
                        "cedar_ember": {
                            "eligible": true,
                            "next_grant_id": "grant-a",
                            "grants": [{"id": "grant-a", "resets_left": 1, "usable_now": true, "clears": ["five_hour"]}]
                        }
                    })),
                })
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join(".credentials.json"),
        json!({"claudeAiOauth":{"accessToken":"secret-token"}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        tmp.path().join(".claude.json"),
        json!({"oauthAccount":{"organizationUuid":"org-a"}}).to_string(),
    )
    .unwrap();
    let redeemed = Arc::new(AtomicBool::new(false));
    let http = Arc::new(ClaudeHttp {
        redeemed: redeemed.clone(),
        posts: AtomicUsize::new(0),
    });
    let provider = NativeProvider::new(
        Arc::new(InstanceSpec {
            instance_id: "claude-a".into(),
            driver: "claudeAgent".into(),
            display_name: Some("Claude".into()),
            accent_color: None,
            enabled: true,
            config: json!({"homePath": tmp.path()}),
            variables: vec![],
        }),
        NativeProviderContext {
            environment: Environment::default(),
            home: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            platform: Platform::Linux,
            managed_mcp: false,
            server_version: "0.0.1".into(),
        },
        Arc::new(SharedClaudeProbe(redeemed)),
        Arc::new(ClaudeExec),
        Arc::new(TickClock(AtomicI64::new(1_800_000_000_000))),
        Arc::new(Manifest::bundled().unwrap()),
    )
    .with_reset_coordinator(Arc::new(ResetCreditCoordinator::default()))
    .with_reset_client(Arc::new(ClaudeResetClient {
        http: http.clone(),
        clock: Arc::new(TickClock(AtomicI64::new(1_800_000_000_000))),
        platform: Platform::Linux,
    }));

    provider.snapshot(None, false).await.unwrap();
    let first = provider.consume_reset_credit(Some("grant-a")).await;
    assert_eq!(first, Err(ResetCreditFailure::ClaudeRefreshFailed));
    let stored = provider.current_snapshot().await.unwrap();
    assert!(
        stored
            .usage_limits
            .as_ref()
            .and_then(Option::as_ref)
            .and_then(|u| u.reset_credits.as_ref())
            .and_then(Option::as_ref)
            .is_none(),
        "Z01: Claude stale reset_credits must be cleared even when snapshot() preserved old usage"
    );
    let second = provider
        .consume_reset_credit(Some("grant-a"))
        .await
        .unwrap();
    assert_eq!(second, Outcome::NoCredit);
    assert_eq!(
        http.posts.load(Ordering::SeqCst),
        1,
        "second press after unconfirmed refresh must not send a second POST"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_cancel_then_repress_race_never_spuriously_aborts_or_double_sends() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::sync::{Notify, Semaphore};

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum E {
        Aborted,
    }
    #[derive(Default)]
    struct Counters {
        posts: AtomicUsize,
        after_runs: AtomicUsize,
        consume_dropped: AtomicUsize,
    }
    struct DropFlag(Arc<Counters>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.consume_dropped.fetch_add(1, Ordering::SeqCst);
        }
    }

    async fn run_redeem(
        c: Arc<ResetCreditCoordinator>,
        account: &'static str,
        credit: &'static str,
        counters: Arc<Counters>,
        gate: Option<Arc<Semaphore>>,
        started: Option<Arc<Notify>>,
    ) -> Result<Outcome, E> {
        let counters_after = counters.clone();
        c.redeem_with_refresh(
            account,
            credit,
            move |_key| async move {
                let _flag = DropFlag(counters.clone());
                counters.posts.fetch_add(1, Ordering::SeqCst);
                if let Some(started) = started {
                    started.notify_one();
                }
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                Ok(Outcome::Reset)
            },
            |_: &E| true,
            move |outcome| async move {
                counters_after.after_runs.fetch_add(1, Ordering::SeqCst);
                Ok(outcome)
            },
            E::Aborted,
        )
        .await
    }

    // 1. Finding 2: 400-iteration repress race on multi-thread runtime must yield 0 spurious
    //    Aborted errors and 0 double POSTs.
    let (mut ok, mut aborted, mut double, mut other) = (0usize, 0usize, 0usize, 0usize);
    for i in 0..400 {
        let c = Arc::new(ResetCreditCoordinator::default());
        let a = Arc::new(Counters::default());
        let b = Arc::new(Counters::default());
        let gate = Arc::new(Semaphore::new(0));
        let b_gate = Arc::new(Semaphore::new(0));
        let started = Arc::new(Notify::new());
        let a_task = tokio::spawn(run_redeem(
            c.clone(),
            "acct",
            "a",
            a.clone(),
            Some(gate.clone()),
            Some(started.clone()),
        ));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let b1 = tokio::spawn(run_redeem(
            c.clone(),
            "acct",
            "b",
            b.clone(),
            Some(b_gate.clone()),
            None,
        ));
        for _ in 0..(i % 5) {
            tokio::task::yield_now().await;
        }
        b1.abort();
        for _ in 0..(i % 3) {
            tokio::task::yield_now().await;
        }
        gate.add_permits(1);

        // The abort may still be pending when B starts. Keep B's consume open until
        // the repress registers so it cannot legitimately start a second flight.
        let mut b2 = Box::pin(run_redeem(
            c.clone(),
            "acct",
            "b",
            b.clone(),
            Some(b_gate.clone()),
            None,
        ));
        assert!(futures::poll!(b2.as_mut()).is_pending());
        assert!(b1.await.unwrap_err().is_cancelled());
        // The first poll may have parked on the account lock while B1 held it.
        assert!(futures::poll!(tokio::task::unconstrained(b2.as_mut())).is_pending());
        b_gate.add_permits(2);
        a_task.await.unwrap().unwrap();
        let res = tokio::time::timeout(Duration::from_secs(5), b2)
            .await
            .unwrap();
        // A flight orphaned by B1's abort would POST after B2 returns. Give it time to, then
        // join every redemption task, before counting. Shutdown alone would cancel it unsent.
        tokio::time::sleep(Duration::from_millis(20)).await;
        c.shutdown(Duration::from_secs(5)).await;
        match (&res, b.posts.load(Ordering::SeqCst)) {
            (Ok(_), 1) => ok += 1,
            (Err(E::Aborted), 0) => aborted += 1,
            (_, p) if p > 1 => double += 1,
            _ => other += 1,
        }
    }
    assert_eq!(double, 0, "a credit must never be sent twice");
    assert_eq!(
        aborted, 0,
        "repress racing a cancelled queued redemption must never return spurious Aborted (ok={ok}, other={other})"
    );
    assert_eq!(other, 0, "unexpected repress outcome (ok={ok})");
    assert_eq!(ok, 400);

    // 2. 500 rapid cancels behind an active flight must never wedge the account.
    {
        let c = Arc::new(ResetCreditCoordinator::default());
        let a = Arc::new(Counters::default());
        let b = Arc::new(Counters::default());
        let gate = Arc::new(Semaphore::new(0));
        let started = Arc::new(Notify::new());
        let a_task = tokio::spawn(run_redeem(
            c.clone(),
            "acct",
            "a",
            a.clone(),
            Some(gate.clone()),
            Some(started.clone()),
        ));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let mut cancelled = Vec::with_capacity(500);
        for _ in 0..500 {
            let t = tokio::spawn(run_redeem(c.clone(), "acct", "b", b.clone(), None, None));
            tokio::task::yield_now().await;
            t.abort();
            cancelled.push(t);
        }
        for task in cancelled {
            assert!(task.await.unwrap_err().is_cancelled());
        }
        gate.add_permits(1);
        a_task.await.unwrap().unwrap();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            run_redeem(c.clone(), "acct", "b", b.clone(), None, None),
        )
        .await
        .expect("account must not wedge")
        .unwrap();
        assert_eq!(res, Outcome::Reset);
        assert_eq!(b.posts.load(Ordering::SeqCst), 1);
    }

    // 3. Once the POST has started, cancelling all callers must neither abort it nor skip `after`.
    {
        let c = Arc::new(ResetCreditCoordinator::default());
        let a = Arc::new(Counters::default());
        let gate = Arc::new(Semaphore::new(0));
        let started = Arc::new(Notify::new());
        let leader = tokio::spawn(run_redeem(
            c.clone(),
            "acct",
            "a",
            a.clone(),
            Some(gate.clone()),
            Some(started.clone()),
        ));
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        let joiner = tokio::spawn(run_redeem(c.clone(), "acct", "a", a.clone(), None, None));
        tokio::time::sleep(Duration::from_millis(20)).await;
        leader.abort();
        joiner.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(a.consume_dropped.load(Ordering::SeqCst), 0);
        gate.add_permits(1);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(a.posts.load(Ordering::SeqCst), 1);
        assert_eq!(a.after_runs.load(Ordering::SeqCst), 1);
    }

    // 4. Concurrent redemptions racing shutdown: zero consumes may start after shutdown returns.
    {
        use std::sync::atomic::AtomicBool;
        let mut late_total = 0usize;
        for round in 0..40u64 {
            let c = Arc::new(ResetCreditCoordinator::default());
            let returned = Arc::new(AtomicBool::new(false));
            let late = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::with_capacity(32);
            for n in 0..32u64 {
                let c = c.clone();
                let returned = returned.clone();
                let late = late.clone();
                handles.push(tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_micros((n * 37 + round * 11) % 400)).await;
                    let account = format!("acct-{n}");
                    c.redeem_with_refresh(
                        &account,
                        "x",
                        move |_k| async move {
                            if returned.load(Ordering::SeqCst) {
                                late.fetch_add(1, Ordering::SeqCst);
                            }
                            tokio::time::sleep(Duration::from_millis(2)).await;
                            Ok(Outcome::Reset)
                        },
                        |_: &E| true,
                        |o| async move { Ok(o) },
                        E::Aborted,
                    )
                    .await
                }));
            }
            tokio::time::sleep(Duration::from_micros((round * 53) % 500)).await;
            c.shutdown(Duration::from_secs(3)).await;
            returned.store(true, Ordering::SeqCst);
            for h in handles {
                let _ = h.await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            late_total += late.load(Ordering::SeqCst);
        }
        assert_eq!(late_total, 0, "no consume may start after shutdown returns");
    }
}

#[tokio::test]
async fn coordinator_repress_joins_started_flight_after_all_callers_leave() {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };
    use tokio::sync::{Notify, Semaphore};

    let coordinator = ResetCreditCoordinator::default();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Semaphore::new(0));
    let consumes = Arc::new(AtomicUsize::new(0));
    let press = || {
        let (started, release, consumes) = (started.clone(), release.clone(), consumes.clone());
        coordinator.redeem(
            "account",
            "credit",
            move |_| async move {
                consumes.fetch_add(1, Ordering::SeqCst);
                started.notify_one();
                release.acquire().await.unwrap().forget();
                Ok(Outcome::Reset)
            },
            |_| true,
            ClaudeResetError::Unconfirmed,
        )
    };

    let mut first = Box::pin(press());
    assert!(futures::poll!(first.as_mut()).is_pending());
    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let mut joiner = Box::pin(press());
    assert!(futures::poll!(joiner.as_mut()).is_pending());
    drop(first);
    drop(joiner);

    let mut repress = Box::pin(press());
    assert!(futures::poll!(repress.as_mut()).is_pending());
    release.add_permits(2);
    let result = tokio::time::timeout(Duration::from_secs(5), repress)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result, Outcome::AlreadyRedeemed);
    assert_eq!(consumes.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r4_codex_cancelled_caller_publishes_refreshed_snapshot_through_managed_and_service() {
    use std::{
        sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
        time::Duration,
    };
    use t3_contracts::{
        provider_instance::ProviderInstanceId,
        provider_usage_limits::{
            ProviderConsumeResetCreditInput, ProviderInstanceConsumeResetCreditInput,
        },
    };
    use t3_provider::{
        auth::AuthService,
        catalog::Manifest,
        discovery::{Driver, VersionProbe},
        environment::Environment,
        instances::InstanceSpec,
        maintenance::MaintenanceAction,
        managed_provider::{BackgroundPolicy, ManagedOptions},
        native_probe::{NativeProbe, ProbeLaunch},
        native_provider::{ExecutableProbe, NativeProvider, NativeProviderContext},
        service::{CatalogRefresh, MaintenanceExecutor, ProviderService},
    };

    struct TickClock(AtomicI64);
    impl ProviderClock for TickClock {
        fn now_ms(&self) -> i64 {
            self.0.fetch_add(1_000, Ordering::SeqCst)
        }
    }
    struct CodexExec;
    #[async_trait]
    impl ExecutableProbe for CodexExec {
        async fn version(
            &self,
            _: Driver,
            binary: &str,
            _: &Environment,
            _: &std::path::Path,
        ) -> ServiceResult<VersionProbe> {
            Ok(VersionProbe {
                installed: true,
                version: Some("0.200.0".into()),
                status: t3_contracts::server::ServerProviderState::Ready,
                message: None,
                resolved_executable: Some(binary.into()),
            })
        }
    }
    struct NoopExecutor;
    #[async_trait]
    impl MaintenanceExecutor for NoopExecutor {
        async fn execute(&self, _: MaintenanceAction) -> ServiceResult<()> {
            Ok(())
        }
    }
    struct NoopCatalog;
    #[async_trait]
    impl CatalogRefresh for NoopCatalog {
        async fn refresh(&self) -> ServiceResult<()> {
            Ok(())
        }
    }
    #[derive(Default)]
    struct GatedCodex {
        redeemed: AtomicBool,
        consumes: AtomicUsize,
        gate_post: AtomicBool,
        post_started: tokio::sync::Notify,
        post_release: tokio::sync::Notify,
        gate_refresh: AtomicBool,
        refresh_started: tokio::sync::Notify,
        refresh_release: tokio::sync::Notify,
    }
    #[async_trait]
    impl NativeProbe for GatedCodex {
        async fn codex(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            let redeemed = self.redeemed.load(Ordering::SeqCst);
            if redeemed && self.gate_refresh.load(Ordering::SeqCst) {
                self.refresh_started.notify_one();
                self.refresh_release.notified().await;
            }
            Ok(Sensitive::new(json!({
                "account": {"type": "chatgpt", "email": "me@example.invalid", "planType": "plus"},
                "nativeUsage": true,
                "rateLimits": {
                    "rateLimits": {
                        "primary": {
                            "usedPercent": if redeemed { 0 } else { 100 },
                            "windowDurationMins": 300,
                            "resetsAt": 1_893_456_000
                        }
                    },
                    "rateLimitResetCredits": {"availableCount": if redeemed { 1 } else { 2 }}
                },
                "models": []
            })))
        }
        async fn claude(&self, _: ProbeLaunch) -> ServiceResult<Sensitive<Value>> {
            Err(ServiceError::Unavailable)
        }
        async fn consume_codex_reset(&self, _: ProbeLaunch, _: String) -> ServiceResult<Outcome> {
            self.consumes.fetch_add(1, Ordering::SeqCst);
            if self.gate_post.load(Ordering::SeqCst) {
                self.post_started.notify_one();
                self.post_release.notified().await;
            }
            self.redeemed.store(true, Ordering::SeqCst);
            Ok(Outcome::Reset)
        }
    }

    // Cancel the ONLY caller during POST and during post-reset refresh; both the subscribed
    // ProviderService update stream and `get_providers()` (backing `getConfig`) must receive the
    // refreshed snapshot (kills Z14, Z17, Z18 for Codex).
    for during_refresh in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let probe = Arc::new(GatedCodex::default());
        let (_bg_tx, bg_rx) = tokio::sync::watch::channel(BackgroundPolicy::default());
        let native = NativeProvider::new(
            Arc::new(InstanceSpec {
                instance_id: "codex-a".into(),
                driver: "codex".into(),
                display_name: Some("Codex".into()),
                accent_color: None,
                enabled: true,
                config: json!({}),
                variables: vec![],
            }),
            NativeProviderContext {
                environment: Environment::default(),
                home: tmp.path().to_path_buf(),
                cwd: tmp.path().to_path_buf(),
                platform: Platform::Linux,
                managed_mcp: false,
                server_version: "0.0.1".into(),
            },
            probe.clone(),
            Arc::new(CodexExec),
            Arc::new(TickClock(AtomicI64::new(1_800_000_000_000))),
            Arc::new(Manifest::bundled().unwrap()),
        )
        .with_reset_coordinator(Arc::new(ResetCreditCoordinator::default()));
        let managed = native.into_managed(ManagedOptions::new(bg_rx)).unwrap();

        let service = ProviderService::new(
            Arc::new(AuthService::default()),
            Arc::new(NoopExecutor),
            Arc::new(NoopCatalog),
            Arc::new(TickClock(AtomicI64::new(1_800_000_000_000))),
            Arc::new(Manifest::bundled().unwrap()),
            "0.1.0".into(),
        );
        service.register(managed.clone()).await;
        service
            .refresh_providers(serde_json::from_value(json!({"fresh": true})).unwrap())
            .await
            .unwrap();
        let mut updates = service.subscribe();
        let _ = updates.borrow_and_update();

        let (gate, started, release) = if during_refresh {
            (
                &probe.gate_refresh,
                &probe.refresh_started,
                &probe.refresh_release,
            )
        } else {
            (&probe.gate_post, &probe.post_started, &probe.post_release)
        };
        gate.store(true, Ordering::SeqCst);

        let caller = tokio::spawn({
            let service = service.clone();
            async move {
                service
                    .consume_reset_credit(
                        ProviderConsumeResetCreditInput::ProviderInstanceConsumeResetCreditInput(
                            ProviderInstanceConsumeResetCreditInput {
                                instance_id: ProviderInstanceId("codex-a".into()),
                                credit_id: None,
                            },
                        ),
                    )
                    .await
            }
        });
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        tokio::time::sleep(Duration::from_millis(50)).await;

        gate.store(false, Ordering::SeqCst);
        release.notify_one();

        let mut published_refreshed = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if tokio::time::timeout(remaining, updates.changed())
                .await
                .is_err()
            {
                break;
            }
            let _ = updates.borrow_and_update();
            let providers = service.get_providers().await;
            if let Some(codex) = providers.0.iter().find(|p| p.instance_id.0 == "codex-a")
                && let Some(Some(limits)) = &codex.usage_limits
                && let Some(Some(credits)) = &limits.reset_credits
                && credits.available_count == 1
                && serde_json::to_value(&limits.windows[0].used_percent).unwrap() == json!(0)
            {
                published_refreshed = true;
                break;
            }
        }
        assert!(
            published_refreshed,
            "Finding 1 (Codex during_refresh={during_refresh}): cancelled caller's refreshed snapshot must publish through ManagedProvider & ProviderService (kills Z14/Z17/Z18)"
        );
        let providers = service.get_providers().await;
        let codex = providers
            .0
            .iter()
            .find(|p| p.instance_id.0 == "codex-a")
            .unwrap();
        let limits = codex.usage_limits.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(
            serde_json::to_value(&limits.windows[0].used_percent).unwrap(),
            json!(0)
        );
        assert_eq!(
            limits
                .reset_credits
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .available_count,
            1
        );
        assert_eq!(probe.consumes.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn r4_managed_provider_publishes_synchronously_on_ok_and_refresh_failure() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use t3_contracts::{provider_instance::ProviderInstanceId, server::ServerProvider};
    use t3_provider::{
        managed_provider::{BackgroundPolicy, ManagedOptions, ManagedProvider},
        service::{ProviderInstanceService, ResetCreditFailure},
    };

    // Mock source WITHOUT `subscribe_reset_snapshots()` so `ManagedProvider::consume_reset_credit`'s
    // direct `publish_snapshot` path is exercised exclusively (kills R5 and N16a).
    struct DirectSource {
        id: ProviderInstanceId,
        snapshot: Mutex<ServerProvider>,
        fail_refresh: AtomicBool,
        step: AtomicUsize,
    }
    #[async_trait]
    impl ProviderInstanceService for DirectSource {
        fn instance_id(&self) -> &ProviderInstanceId {
            &self.id
        }
        async fn current_snapshot(&self) -> Option<ServerProvider> {
            Some(self.snapshot.lock().await.clone())
        }
        async fn snapshot(&self, _: Option<&str>, _: bool) -> ServiceResult<ServerProvider> {
            Ok(self.snapshot.lock().await.clone())
        }
        async fn consume_reset_credit(
            &self,
            _: Option<&str>,
        ) -> Result<Outcome, ResetCreditFailure> {
            let n = self.step.fetch_add(1, Ordering::SeqCst) + 1;
            let mut snap = self.snapshot.lock().await;
            snap.usage_limits = Some(Some(
                serde_json::from_value(json!({
                    "checkedAt": format!("2026-06-20T00:00:0{n}Z"),
                    "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":0}],
                    "resetCredits": null
                }))
                .unwrap(),
            ));
            if self.fail_refresh.load(Ordering::SeqCst) {
                Err(ResetCreditFailure::ClaudeRefreshFailed)
            } else {
                Ok(Outcome::Reset)
            }
        }
    }

    let initial: ServerProvider = serde_json::from_value(json!({
        "instanceId": "claude-direct",
        "driver": "claudeAgent",
        "enabled": true,
        "installed": true,
        "version": "2.1.301",
        "status": "ready",
        "auth": {"status": "authenticated"},
        "checkedAt": "2026-06-20T00:00:00Z",
        "models": [],
        "skills": [],
        "slashCommands": [],
        "usageLimits": {
            "checkedAt": "2026-06-20T00:00:00Z",
            "windows": [{"id":"five_hour","kind":"session","label":"Session","usedPercent":100}],
            "resetCredits": {"availableCount": 1, "nextCreditId": "grant-1"}
        }
    }))
    .unwrap();
    let source = Arc::new(DirectSource {
        id: ProviderInstanceId("claude-direct".into()),
        snapshot: Mutex::new(initial.clone()),
        fail_refresh: AtomicBool::new(false),
        step: AtomicUsize::new(0),
    });
    let (_bg_tx, bg_rx) = tokio::sync::watch::channel(BackgroundPolicy::default());
    let managed = ManagedProvider::new(source.clone(), initial, ManagedOptions::new(bg_rx))
        .expect("managed provider");
    let mut sub = managed.subscribe_snapshots().unwrap();
    let _ = sub.borrow_and_update();

    // 1. Ok(Outcome::Reset) publishes synchronously (kills N16a).
    let ok_res = managed.consume_reset_credit(None).await.unwrap();
    assert_eq!(ok_res, Outcome::Reset);
    assert!(
        sub.has_changed().unwrap(),
        "N16a: ManagedProvider must publish updated snapshot on Ok(Reset)"
    );
    let published_ok = sub.borrow_and_update().clone().unwrap();
    assert_eq!(
        published_ok
            .usage_limits
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .checked_at
            .0,
        "2026-06-20T00:00:01Z"
    );
    assert_eq!(
        managed
            .current()
            .await
            .usage_limits
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .checked_at
            .0,
        "2026-06-20T00:00:01Z"
    );

    // 2. Err(ClaudeRefreshFailed) ALSO publishes synchronously (kills R5 and N16a).
    source.fail_refresh.store(true, Ordering::SeqCst);
    let err_res = managed.consume_reset_credit(None).await.unwrap_err();
    assert_eq!(err_res, ResetCreditFailure::ClaudeRefreshFailed);
    assert!(
        sub.has_changed().unwrap(),
        "R5: ManagedProvider must publish updated snapshot on ClaudeRefreshFailed"
    );
    let published_err = sub.borrow_and_update().clone().unwrap();
    assert_eq!(
        published_err
            .usage_limits
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .checked_at
            .0,
        "2026-06-20T00:00:02Z"
    );
    assert_eq!(
        managed
            .current()
            .await
            .usage_limits
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .checked_at
            .0,
        "2026-06-20T00:00:02Z"
    );
}
