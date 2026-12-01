#![allow(clippy::unwrap_used)]
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Arc};
use t3_contracts::provider_usage_limits::ProviderConsumeResetCreditOutcome as Outcome;
use t3_provider::{environment::Platform, reset_credits::*, sensitive::*, transport::*};
use tokio::sync::{Mutex, mpsc};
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
#[tokio::test]
async fn unsettled_redemptions_and_disconnected_clients_reuse_the_same_account_idempotency_key() {
    let coordinator = Arc::new(ResetCreditCoordinator::default());
    let mut keys = vec![];
    let result = coordinator
        .redeem(
            "account",
            |key| {
                keys.push(key);
                async { Err::<Outcome, _>(ClaudeResetError::Unconfirmed) }
            },
            ClaudeResetError::settled,
        )
        .await;
    assert_eq!(result.unwrap_err(), ClaudeResetError::Unconfirmed);
    let (sent, mut received) = mpsc::unbounded_channel();
    let request = tokio::spawn({
        let coordinator = coordinator.clone();
        async move {
            coordinator
                .redeem(
                    "account",
                    |key| async move {
                        sent.send(key).unwrap();
                        std::future::pending::<Result<Outcome, ClaudeResetError>>().await
                    },
                    ClaudeResetError::settled,
                )
                .await
        }
    });
    let admitted = received.recv().await.unwrap();
    assert_eq!(admitted, keys[0]);
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    coordinator
        .redeem(
            "account",
            |key| {
                keys.push(key);
                async { Ok::<_, ClaudeResetError>(Outcome::Reset) }
            },
            ClaudeResetError::settled,
        )
        .await
        .unwrap();
    assert_eq!(keys[0], keys[1]);
    coordinator
        .redeem(
            "account",
            |key| {
                keys.push(key);
                async { Err::<Outcome, _>(ClaudeResetError::CoolingDown) }
            },
            ClaudeResetError::settled,
        )
        .await
        .unwrap_err();
    assert_ne!(keys[1], keys[2]);
    coordinator
        .redeem(
            "account",
            |key| {
                keys.push(key);
                async { Ok::<_, ClaudeResetError>(Outcome::NoCredit) }
            },
            ClaudeResetError::settled,
        )
        .await
        .unwrap();
    assert_ne!(keys[2], keys[3]);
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
                    |_key| {
                        let spends = spends.clone();
                        let started = started.clone();
                        let release = release.clone();
                        async move {
                            spends.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            started.notify_one();
                            release.notified().await;
                            Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                        }
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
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
                    |_key| {
                        let spends = spends.clone();
                        async move {
                            spends.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            Ok::<Outcome, ClaudeResetError>(Outcome::Reset)
                        }
                    },
                    ClaudeResetError::settled,
                    |outcome| async move { Ok::<Outcome, ClaudeResetError>(outcome) },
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
