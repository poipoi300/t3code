//! Managed T3 Connect sign-in against a fake identity provider: the happy path, and each way a
//! return can be wrong or hostile.
#![allow(clippy::unwrap_used)]

mod support {
    pub mod fake_server;
}

use std::{cell::Cell, rc::Rc};
use support::fake_server::*;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, RelayConfig},
    connection::{ConnectionMode, PairingInput, Phase},
    managed_auth::{
        HostSessionStore, ManagedAuthConfig, ManagedSession, SignInController, SignInError,
    },
    platform::{
        HostAction, HostReply, Platform, PlatformError, PlatformEvent, Storage, StorageArea,
    },
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const RETURN: &str = "http://127.0.0.1:43111/callback";

fn config() -> ManagedAuthConfig {
    ManagedAuthConfig::new(IDENTITY, IDENTITY_CLIENT)
        .unwrap()
        .allow_return("http://127.0.0.1:*/callback")
        .unwrap()
        .allow_return("t3code://auth/callback")
        .unwrap()
        .allow_redirect("/settings/connections")
        .unwrap()
        .allow_redirect("/settings/*")
        .unwrap()
}

struct Rig {
    harness: Harness,
    session: ManagedSession,
    /// How many times the session said that who is signed in changed.
    changes: Rc<Cell<usize>>,
}

fn rig_with(config: Option<ManagedAuthConfig>) -> Rig {
    let harness = Harness::new("env");
    let changes = Rc::new(Cell::new(0));
    let (counter, fake) = (changes.clone(), harness.platform.fake.clone());
    let platform: Rc<dyn Platform> = Rc::new(harness.platform.clone());
    let session = ManagedSession::new(
        platform,
        config,
        Rc::new(move || {
            counter.set(counter.get() + 1);
            fake.emit(PlatformEvent::CredentialsChanged);
        }),
    );
    Rig {
        harness,
        session,
        changes,
    }
}

fn rig() -> Rig {
    rig_with(Some(config()))
}

impl Rig {
    fn begin(&self) -> t3_client::managed_auth::SignInStart {
        self.session
            .begin_sign_in(RETURN, Some("/settings/connections"))
            .unwrap()
    }

    fn complete(
        &mut self,
        callback: &str,
    ) -> Result<t3_client::managed_auth::SignInOutcome, SignInError> {
        let session = self.session.clone();
        let callback = callback.to_owned();
        self.harness
            .run(async move { session.complete_sign_in(&callback).await })
    }

    /// Starts a sign-in, signs `ACCOUNT` in at the provider, and returns the callback.
    fn authorized(&self) -> (t3_client::managed_auth::SignInStart, String) {
        let start = self.begin();
        let callback = self
            .harness
            .server()
            .identity_authorize(&start.authorize_url, ACCOUNT);
        (start, callback)
    }

    fn identity(&mut self) -> Result<Option<String>, PlatformError> {
        let session = self.session.clone();
        self.harness
            .run(async move { session.identity().await })
            .map(|identity| identity.map(|identity| identity.account_id))
    }

    fn token(&mut self) -> Result<Option<String>, PlatformError> {
        let session = self.session.clone();
        self.harness.run(async move { session.token().await })
    }

    fn saved_sessions(&mut self) -> usize {
        let platform = self.harness.platform.clone();
        self.harness.run(async move {
            platform
                .list(StorageArea::Secure, "managed-auth-session".into())
                .await
                .unwrap()
                .len()
        })
    }

    fn token_requests(&self) -> Vec<String> {
        self.harness.server().identity.borrow().requests.clone()
    }
}

fn query(url: &str, name: &str) -> String {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

#[test]
fn a_sign_in_returns_a_session_the_host_answers_from() {
    let mut rig = rig();
    assert_eq!(rig.identity().unwrap(), None, "nothing is signed in yet");
    let (start, callback) = rig.authorized();

    let url = &start.authorize_url;
    assert!(url.starts_with("https://identity.test/oauth/authorize?"));
    assert_eq!(query(url, "client_id"), IDENTITY_CLIENT);
    assert_eq!(query(url, "redirect_uri"), RETURN);
    assert_eq!(query(url, "response_type"), "code");
    assert_eq!(query(url, "scope"), "openid profile email offline_access");
    assert_eq!(query(url, "code_challenge_method"), "S256");
    for name in ["state", "nonce", "code_challenge"] {
        assert!(query(url, name).len() >= 43, "{name}");
    }

    let outcome = rig.complete(&callback).unwrap();
    assert_eq!(outcome.redirect, "/settings/connections");
    assert_eq!(outcome.session.account_id, ACCOUNT);
    assert_eq!(rig.token_requests(), ["authorization_code"]);
    assert_eq!(rig.changes.get(), 1);
    assert_eq!(rig.saved_sessions(), 1);
    assert_eq!(rig.identity().unwrap().as_deref(), Some(ACCOUNT));
    assert_eq!(
        rig.token().unwrap(),
        Some(outcome.session.access_token().to_owned())
    );
    // The host action the shell forwards answers the same.
    let session = rig.session.clone();
    let reply = rig.harness.run(async move {
        session
            .host_action(&HostAction::CloudIdentity)
            .unwrap()
            .await
    });
    assert!(matches!(reply, Ok(HostReply::Text(Some(account))) if account == ACCOUNT));
    // No token reaches a debug print.
    let printed = format!("{outcome:?} {:?} {start:?}", outcome.session);
    assert!(
        !printed.contains(outcome.session.access_token()),
        "{printed}"
    );
    assert!(
        !printed.contains(&query(&start.authorize_url, "state")),
        "{printed}"
    );
}

#[test]
fn every_sign_in_has_its_own_state_nonce_and_challenge() {
    let rig = rig();
    let (first, second) = (rig.begin(), rig.begin());
    for name in ["state", "nonce", "code_challenge"] {
        assert_ne!(
            query(&first.authorize_url, name),
            query(&second.authorize_url, name),
            "{name}"
        );
    }
}

#[test]
fn a_replayed_return_is_refused_and_exchanges_nothing() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.complete(&callback).unwrap();
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    assert_eq!(rig.token_requests(), ["authorization_code"]);
    assert_eq!(rig.changes.get(), 1);
}

#[test]
fn a_state_is_spent_even_when_the_exchange_fails() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.harness.server().identity.borrow_mut().nonce_override = Some("another".into());
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::NonceMismatch
    );
    rig.harness.server().identity.borrow_mut().nonce_override = None;
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
}

#[test]
fn an_id_token_for_another_request_signs_nobody_in() {
    for (what, expected) in [
        ("nonce", SignInError::NonceMismatch),
        ("issuer", SignInError::IssuerMismatch),
        ("audience", SignInError::AudienceMismatch),
    ] {
        let mut rig = rig();
        let (_, callback) = rig.authorized();
        {
            let mut identity = rig.harness.server().identity.borrow_mut();
            match what {
                "nonce" => identity.nonce_override = Some("replayed-nonce".into()),
                "issuer" => identity.issuer_override = Some("https://evil.test".into()),
                _ => identity.audience_override = Some("another-client".into()),
            }
        }
        assert_eq!(rig.complete(&callback).unwrap_err(), expected, "{what}");
        assert_eq!(rig.identity().unwrap(), None, "{what}");
        assert_eq!(rig.saved_sessions(), 0, "{what}");
        assert_eq!(rig.changes.get(), 0, "{what}");
    }
}

#[test]
fn an_id_token_names_this_client_as_its_authorized_party_or_none() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.harness.server().identity.borrow_mut().azp = Some("another-client".into());
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::AudienceMismatch
    );
    assert_eq!(rig.identity().unwrap(), None);
    assert_eq!(rig.saved_sessions(), 0);

    // The state of the failed attempt is spent: a new sign-in whose token names this client.
    let (_, callback) = rig.authorized();
    rig.harness.server().identity.borrow_mut().azp = Some(IDENTITY_CLIENT.into());
    rig.complete(&callback).unwrap();
    assert_eq!(rig.identity().unwrap().as_deref(), Some(ACCOUNT));
}

#[test]
fn an_access_token_for_another_account_than_the_id_token_signs_nobody_in() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.harness
        .server()
        .identity
        .borrow_mut()
        .access_account_override = Some("someone-else".into());
    assert!(matches!(
        rig.complete(&callback).unwrap_err(),
        SignInError::InvalidTokens(_)
    ));
    assert_eq!(rig.saved_sessions(), 0);
}

#[test]
fn a_return_to_a_foreign_address_is_refused_before_its_state_is_read() {
    let mut rig = rig();
    let (start, callback) = rig.authorized();
    let state = query(&start.authorize_url, "state");
    let code = query(&callback, "code");
    for foreign in [
        format!("http://evil.test/callback?code={code}&state={state}"),
        format!("https://127.0.0.1:43111/callback?code={code}&state={state}"),
        format!("http://127.0.0.1:43111/other?code={code}&state={state}"),
        format!("http://127.0.0.1:43111/callback/extra?code={code}&state={state}"),
        format!("http://127.0.0.1.evil.test:43111/callback?code={code}&state={state}"),
        format!("http://127.0.0.1@evil.test/callback?code={code}&state={state}"),
        format!("http://user:pw@127.0.0.1:43111/callback?code={code}&state={state}"),
        format!("http://127.0.0.1:43111/callback?code={code}&state={state}#fragment"),
        format!("http://localhost:43111/callback?code={code}&state={state}"),
        format!("t3code://evil/callback?code={code}&state={state}"),
        "javascript:alert(1)".to_owned(),
        "not a url".to_owned(),
    ] {
        assert_eq!(
            rig.complete(&foreign).unwrap_err(),
            SignInError::ForeignReturn,
            "{foreign}"
        );
    }
    assert!(rig.token_requests().is_empty());
    // The refusals spent nothing: the real return still completes.
    rig.complete(&callback).unwrap();
}

#[test]
fn a_state_from_one_return_address_does_not_complete_at_another_allowed_one() {
    let mut rig = rig();
    let (start, callback) = rig.authorized();
    let moved = format!(
        "http://127.0.0.1:50000/callback?code={}&state={}",
        query(&callback, "code"),
        query(&start.authorize_url, "state")
    );
    assert_eq!(
        rig.complete(&moved).unwrap_err(),
        SignInError::ForeignReturn
    );
    assert!(rig.token_requests().is_empty());
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
}

#[test]
fn a_sign_in_cannot_start_for_a_return_address_that_is_not_allowed() {
    let rig = rig();
    for foreign in [
        "https://evil.test/callback",
        "http://evil.test/callback",
        "http://127.0.0.1:43111/other",
        "http://127.0.0.1:43111/callback?next=https://evil.test",
        "http://127.0.0.1:0/callback",
        "http://localhost:43111/callback",
        "t3code://evil/callback",
        "https://127.0.0.1:43111/callback",
        "javascript:alert(1)",
        "//evil.test/callback",
        "",
    ] {
        assert_eq!(
            rig.session.begin_sign_in(foreign, None).unwrap_err(),
            SignInError::InvalidReturn,
            "{foreign}"
        );
    }
    // The app link and any loopback port are allowed.
    rig.session
        .begin_sign_in("t3code://auth/callback", None)
        .unwrap();
    rig.session
        .begin_sign_in("http://127.0.0.1:1/callback", None)
        .unwrap();
}

#[test]
fn a_sign_in_cannot_be_sent_anywhere_but_an_allowed_app_path() {
    let rig = rig();
    for hostile in [
        "https://evil.test",
        "https://evil.test/settings",
        "//evil.test",
        "//evil.test/settings/connections",
        "/\\evil.test",
        "\\\\evil.test",
        "/%2f/evil.test",
        "/%5Cevil.test",
        "/settings/%2f%2fevil.test",
        "javascript:alert(1)",
        "data:text/html,x",
        "http:evil.test",
        "/settings/../admin",
        "/settings/%2e%2e/admin",
        "/settings/..%2fadmin",
        "/settings/connections\r\nLocation: https://evil.test",
        "/settings/connections\n",
        "/settings connections",
        "/settings/connections#https://evil.test",
        "/https://evil.test",
        "/admin",
        "settings/connections",
        "",
        " /settings",
    ] {
        assert_eq!(
            rig.session
                .begin_sign_in(RETURN, Some(hostile))
                .unwrap_err(),
            SignInError::InvalidRedirect,
            "{hostile:?}"
        );
    }
    for allowed in [
        "/settings/connections",
        "/settings/connections?tab=routes",
        "/settings/access",
        "/settings",
    ] {
        rig.session.begin_sign_in(RETURN, Some(allowed)).unwrap();
    }
}

#[test]
fn a_finished_sign_in_goes_to_the_requested_app_path_or_the_default() {
    for (requested, expected) in [
        (Some("/settings/access"), "/settings/access"),
        (
            Some("/settings/connections?tab=routes"),
            "/settings/connections?tab=routes",
        ),
        (None, "/settings/connections"),
    ] {
        let mut rig = rig();
        let start = rig.session.begin_sign_in(RETURN, requested).unwrap();
        let callback = rig
            .harness
            .server()
            .identity_authorize(&start.authorize_url, ACCOUNT);
        let outcome = rig.complete(&callback).unwrap();
        assert_eq!(outcome.redirect, expected);
        assert!(outcome.redirect.starts_with('/') && !outcome.redirect.starts_with("//"));
    }
}

#[test]
fn a_sign_in_expires() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.harness.platform.fake.advance(10 * 60 * 1000);
    assert_eq!(rig.complete(&callback).unwrap_err(), SignInError::Expired);
    assert!(rig.token_requests().is_empty());
    assert_eq!(rig.identity().unwrap(), None);
    // The expired state is spent as well.
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
}

#[test]
fn a_sign_in_just_inside_its_lifetime_completes() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.harness.platform.fake.advance(10 * 60 * 1000 - 1);
    rig.complete(&callback).unwrap();
}

#[test]
fn a_cancelled_sign_in_cannot_be_completed_later() {
    let mut rig = rig();
    let (start, callback) = rig.authorized();
    rig.session.cancel_sign_in(&start.state);
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    assert!(rig.token_requests().is_empty());
    assert_eq!(rig.changes.get(), 0);
}

#[test]
fn refusing_at_the_provider_is_a_cancel_and_spends_the_state() {
    let mut rig = rig();
    let start = rig.begin();
    let denied = rig.harness.server().identity_deny(&start.authorize_url);
    assert_eq!(rig.complete(&denied).unwrap_err(), SignInError::Cancelled);
    assert_eq!(
        rig.complete(&denied).unwrap_err(),
        SignInError::UnknownState
    );
    assert!(rig.token_requests().is_empty());
}

#[test]
fn malformed_returns_are_refused() {
    let mut rig = rig();
    let (start, callback) = rig.authorized();
    let state = query(&start.authorize_url, "state");
    let code = query(&callback, "code");
    assert_eq!(
        rig.complete(&format!("{RETURN}?code={code}")).unwrap_err(),
        SignInError::MissingState
    );
    assert_eq!(
        rig.complete(&format!("{RETURN}?code={code}&state="))
            .unwrap_err(),
        SignInError::MissingState
    );
    assert_eq!(
        rig.complete(&format!("{RETURN}?code={code}&state=guess"))
            .unwrap_err(),
        SignInError::UnknownState
    );
    assert_eq!(
        rig.complete(&format!("{RETURN}?code={code}&state={state}&state=guess"))
            .unwrap_err(),
        SignInError::Ambiguous
    );
    assert_eq!(
        rig.complete(&format!("{RETURN}?state={state}"))
            .unwrap_err(),
        SignInError::MissingCode
    );
    // The first of those that reached the state check spent it.
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    let start = rig.begin();
    let state = query(&start.authorize_url, "state");
    assert_eq!(
        rig.complete(&format!("{RETURN}?error=server_error%0A&state={state}"))
            .unwrap_err(),
        SignInError::Provider("server_error".into())
    );
    assert!(rig.token_requests().is_empty());
}

#[test]
fn a_provider_that_fails_signs_nobody_in_and_spends_the_state() {
    for (status, unreachable) in [(500, false), (403, false), (200, true)] {
        let mut rig = rig();
        let (_, callback) = rig.authorized();
        {
            let mut identity = rig.harness.server().identity.borrow_mut();
            identity.fail_status = (!unreachable).then_some(status);
            identity.unreachable = unreachable;
        }
        assert!(rig.complete(&callback).is_err());
        assert_eq!(rig.identity().unwrap(), None);
        assert_eq!(rig.saved_sessions(), 0);
        assert_eq!(rig.changes.get(), 0);
        assert_eq!(
            rig.complete(&callback).unwrap_err(),
            SignInError::UnknownState
        );
    }
}

#[test]
fn a_code_cannot_be_used_twice_at_the_provider() {
    // Two sign-ins, one code: the provider spends the code on first use, so a second state
    // carrying the same code gets nothing.
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    let second = rig.begin();
    let stolen = format!(
        "{RETURN}?code={}&state={}",
        query(&callback, "code"),
        query(&second.authorize_url, "state")
    );
    rig.complete(&callback).unwrap();
    assert_eq!(
        rig.complete(&stolen).unwrap_err(),
        SignInError::Rejected(400)
    );
    assert_eq!(rig.identity().unwrap().as_deref(), Some(ACCOUNT));
}

#[test]
fn only_so_many_sign_ins_stay_open() {
    let rig = rig();
    // The fake host's random bytes repeat every 256; stepping them keeps the states distinct.
    let first = rig.begin();
    let mut last = first.clone();
    for _ in 0..20 {
        rig.harness.platform.fake.random_bytes(1).unwrap();
        last = rig.begin();
    }
    let callback = rig
        .harness
        .server()
        .identity_authorize(&first.authorize_url, ACCOUNT);
    let latest = rig
        .harness
        .server()
        .identity_authorize(&last.authorize_url, ACCOUNT);
    let mut rig = rig;
    // The oldest was dropped to make room; the newest is still there.
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    rig.complete(&latest).unwrap();
}

#[test]
fn signing_out_forgets_the_session_and_says_so() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    rig.complete(&callback).unwrap();
    let session = rig.session.clone();
    rig.harness
        .run(async move { session.sign_out().await })
        .unwrap();
    assert_eq!(rig.changes.get(), 2);
    assert_eq!(rig.saved_sessions(), 0);
    // A confirmed sign-out is `Ok(None)`, not an error.
    assert_eq!(rig.identity().unwrap(), None);
    assert_eq!(rig.token().unwrap(), None);
    let session = rig.session.clone();
    let reply = rig.harness.run(async move {
        session
            .host_action(&HostAction::CloudIdentity)
            .unwrap()
            .await
    });
    assert!(matches!(reply, Ok(HostReply::Text(None))));
    // Signing out again is still a sign-out.
    let session = rig.session.clone();
    rig.harness
        .run(async move { session.sign_out().await })
        .unwrap();
}

#[test]
fn signing_out_cancels_sign_ins_in_progress() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    let session = rig.session.clone();
    rig.harness
        .run(async move { session.sign_out().await })
        .unwrap();
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    assert_eq!(rig.identity().unwrap(), None);
}

#[test]
fn an_unreadable_session_is_an_error_never_a_sign_out() {
    let mut rig = rig();
    let platform = rig.harness.platform.clone();
    rig.harness.run(async move {
        platform
            .write(
                StorageArea::Secure,
                vec![t3_client::platform::StorageWrite {
                    key: t3_client::platform::StorageKey::new(
                        "managed-auth-session",
                        None,
                        "current",
                    ),
                    value: Some(b"damaged".to_vec()),
                }],
            )
            .await
            .unwrap();
    });
    assert!(rig.identity().is_err());
    assert!(rig.token().is_err());
    assert_eq!(rig.changes.get(), 0);
    // Signing out replaces the damage.
    let session = rig.session.clone();
    rig.harness
        .run(async move { session.sign_out().await })
        .unwrap();
    assert_eq!(rig.identity().unwrap(), None);
}

#[test]
fn the_session_store_round_trips_through_secure_storage_only() {
    let mut harness = Harness::new("env");
    let platform: Rc<dyn Platform> = Rc::new(harness.platform.clone());
    let rig_session = {
        let counter = Rc::new(Cell::new(0));
        ManagedSession::new(
            platform.clone(),
            Some(config()),
            Rc::new(move || counter.set(1)),
        )
    };
    let server = harness.server().identity_authorize(
        &rig_session
            .begin_sign_in(RETURN, None)
            .unwrap()
            .authorize_url,
        ACCOUNT,
    );
    let session = rig_session.clone();
    let outcome = harness
        .run(async move { session.complete_sign_in(&server).await })
        .unwrap();
    let store = HostSessionStore::new(platform.clone());
    let loaded = harness
        .run(async move { store.load().await })
        .unwrap()
        .unwrap();
    assert_eq!(loaded.account_id, ACCOUNT);
    assert_eq!(loaded.access_token(), outcome.session.access_token());
    assert!(loaded.has_refresh_token());
    let probe = platform.clone();
    let ordinary = harness.run(async move {
        probe
            .list(StorageArea::Ordinary, "managed-auth-session".into())
            .await
            .unwrap()
            .len()
    });
    assert_eq!(ordinary, 0, "tokens never go to ordinary storage");
}

#[test]
fn a_token_that_is_about_to_expire_is_renewed_and_the_session_continues() {
    let mut rig = rig();
    rig.harness.server().identity.borrow_mut().lifetime_secs = Some(120);
    rig.harness.server().identity.borrow_mut().rotate_refresh = true;
    let (_, callback) = rig.authorized();
    let first = rig.complete(&callback).unwrap().session;
    // Fresh: no request.
    assert_eq!(rig.token().unwrap().as_deref(), Some(first.access_token()));
    assert_eq!(rig.token_requests(), ["authorization_code"]);
    rig.harness.platform.fake.advance(100_000);
    let renewed = rig.token().unwrap().unwrap();
    assert_ne!(renewed, first.access_token());
    assert_eq!(
        rig.token_requests(),
        ["authorization_code", "refresh_token"]
    );
    assert_eq!(rig.identity().unwrap().as_deref(), Some(ACCOUNT));
    // The renewed one is saved: asking again does not renew again.
    assert_eq!(rig.token().unwrap().as_deref(), Some(renewed.as_str()));
    assert_eq!(rig.token_requests().len(), 2);
    assert_eq!(rig.changes.get(), 1);
}

#[test]
fn a_session_the_provider_revoked_ends_as_a_confirmed_sign_out() {
    let mut rig = rig();
    rig.harness.server().identity.borrow_mut().lifetime_secs = Some(120);
    let (_, callback) = rig.authorized();
    rig.complete(&callback).unwrap();
    rig.harness.server().identity.borrow_mut().revoked = true;
    rig.harness.platform.fake.advance(100_000);
    assert_eq!(rig.token().unwrap(), None);
    assert_eq!(rig.identity().unwrap(), None);
    assert_eq!(rig.saved_sessions(), 0);
    assert_eq!(rig.changes.get(), 2, "the follower is told");
}

#[test]
fn an_unreachable_provider_does_not_end_the_session() {
    let mut rig = rig();
    rig.harness.server().identity.borrow_mut().lifetime_secs = Some(120);
    let (_, callback) = rig.authorized();
    rig.complete(&callback).unwrap();
    rig.harness.server().identity.borrow_mut().unreachable = true;
    rig.harness.platform.fake.advance(100_000);
    assert!(rig.token().is_err());
    assert_eq!(rig.identity().unwrap().as_deref(), Some(ACCOUNT));
    assert_eq!(rig.changes.get(), 1);
    rig.harness.server().identity.borrow_mut().unreachable = false;
    assert!(rig.token().unwrap().is_some());
}

#[test]
fn without_a_configuration_sign_in_is_off() {
    let mut rig = rig_with(None);
    assert!(!rig.session.is_configured());
    assert_eq!(
        rig.session.begin_sign_in(RETURN, None).unwrap_err(),
        SignInError::NotConfigured
    );
    assert!(matches!(rig.identity(), Err(PlatformError::Unsupported(_))));
    let session = rig.session.clone();
    assert!(matches!(
        rig.harness
            .run(async move { session.host_action(&HostAction::CloudToken).unwrap().await }),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(
        rig.session
            .host_action(&HostAction::ClipboardRead)
            .is_none()
    );
}

#[test]
fn configuration_is_off_until_both_values_are_supplied() {
    use base64::Engine;
    let key = |host: &str| {
        format!(
            "pk_test_{}",
            base64::engine::general_purpose::STANDARD.encode(format!("{host}$"))
        )
    };
    assert_eq!(ManagedAuthConfig::from_values(None, None), Ok(None));
    assert_eq!(
        ManagedAuthConfig::from_values(Some(" "), Some("")),
        Ok(None)
    );
    assert!(ManagedAuthConfig::from_values(Some(&key("clerk.example.com")), None).is_err());
    assert!(ManagedAuthConfig::from_values(None, Some("client")).is_err());
    let config = ManagedAuthConfig::from_values(Some(&key("clerk.example.com")), Some("client"))
        .unwrap()
        .unwrap();
    assert_eq!(config.issuer(), "https://clerk.example.com");
    for bad in [
        "pk_test_!!!",
        "pk_test_",
        "nonsense",
        &key("clerk.example.com/path"),
        &key(""),
    ] {
        assert!(
            ManagedAuthConfig::from_publishable_key(bad, "client").is_err(),
            "{bad}"
        );
    }
    for issuer in [
        "http://clerk.example.com",
        "https://clerk.example.com/path",
        "https://user@clerk.example.com",
        "https://clerk.example.com?x=1",
        "clerk.example.com",
    ] {
        assert!(
            ManagedAuthConfig::new(issuer, "client").is_err(),
            "{issuer}"
        );
    }
    assert!(ManagedAuthConfig::new("https://clerk.example.com", "  ").is_err());
}

#[test]
fn the_allowlists_refuse_unsafe_entries_when_they_are_configured() {
    let base = || ManagedAuthConfig::new(IDENTITY, IDENTITY_CLIENT).unwrap();
    for pattern in [
        "http://evil.test/callback",
        "http://evil.test:*/callback",
        "https://evil.test:*/callback",
        "javascript://x/y",
        "file:///etc/passwd",
        "http://127.0.0.1:0/callback",
        "http://127.0.0.1:99999/callback",
        "http://user@127.0.0.1:1/callback",
        "http://127.0.0.1:1/callback?x=1",
        "http://127.0.0.1:1/callback#x",
        "callback",
        "",
    ] {
        assert!(base().allow_return(pattern).is_err(), "{pattern}");
    }
    for destination in [
        "https://evil.test",
        "//evil.test",
        "/a/../b",
        "settings",
        "/a b",
        "/\\x",
    ] {
        assert!(base().allow_redirect(destination).is_err(), "{destination}");
    }
    let controller = SignInController::new(
        Rc::new(Harness::new("env").platform.clone()),
        base().allow_return("https://app.example/cb").unwrap(),
    );
    // An empty redirect allowlist still has the root as its one destination.
    controller.begin("https://app.example/cb", None).unwrap();
    assert_eq!(
        controller
            .begin("https://app.example/cb", Some("/settings"))
            .unwrap_err(),
        SignInError::InvalidRedirect
    );
    assert_eq!(
        controller.begin(RETURN, None).unwrap_err(),
        SignInError::InvalidReturn
    );
}

// ---------------------------------------------------------------------------------------------
// The session as the host's cloud session: a confirmed sign-out reaches the relay cleanup.
// ---------------------------------------------------------------------------------------------

#[test]
fn signing_out_of_the_managed_session_removes_relay_routes_and_keeps_direct_pairings() {
    let mut harness = Harness::new("env");
    harness.server().state.borrow_mut().signed_in = true;
    let platform: Rc<dyn Platform> = Rc::new(harness.platform.clone());
    let fake = harness.platform.fake.clone();
    let session = ManagedSession::new(
        platform,
        Some(config()),
        Rc::new(move || fake.emit(PlatformEvent::CredentialsChanged)),
    );
    let hook_session = session.clone();
    *harness.platform.cloud_session.borrow_mut() =
        Some(Rc::new(move |action| hook_session.host_action(action)));

    let client = ClientRuntime::with_relay(
        harness.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        harness.spawner(),
        RelayConfig {
            relay_url: RELAY.into(),
            client_id: t3_contracts::relay::RelayPublicClientId::T3Web,
        },
    );
    harness
        .run(client.pair(PairingInput {
            pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
            ..PairingInput::default()
        }))
        .unwrap();
    harness.run(client.restore()).unwrap();
    assert!(
        client.relay_route_review(&environment("env")).is_none(),
        "signed out"
    );

    // Sign in through the provider; the follower sees the account and the relay lists the host.
    let start = session.begin_sign_in(RETURN, None).unwrap();
    let callback = harness
        .server()
        .identity_authorize(&start.authorize_url, ACCOUNT);
    let completing = session.clone();
    harness
        .run(async move { completing.complete_sign_in(&callback).await })
        .unwrap();
    harness.advance(5_000);
    harness.run(client.refresh_relay());
    let review = client.relay_route_review(&environment("env")).unwrap();
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
    harness.advance(5_000);
    let routes = |client: &ClientRuntime<TestPlatform>| {
        client.environments()[0]
            .routes
            .iter()
            .map(|route| route.mode.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        routes(&client),
        [ConnectionMode::Remote, ConnectionMode::Relay]
    );
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);

    // The user signs out: the session answers `Ok(None)` and announces it.
    let leaving = session.clone();
    harness
        .run(async move { leaving.sign_out().await })
        .unwrap();
    harness.advance(5_000);
    assert_eq!(routes(&client), [ConnectionMode::Remote]);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    let platform = harness.platform.clone();
    let remaining = harness.run(async move {
        platform
            .list(StorageArea::Secure, "authorization.remote-dpop".into())
            .await
            .unwrap()
            .len()
    });
    assert_eq!(remaining, 0);
}

// ---------------------------------------------------------------------------------------------
// Interleavings: a request to the provider that is still in flight when the account changes.
// ---------------------------------------------------------------------------------------------

const OTHER: &str = "user_other";

type TokenSlot = Rc<std::cell::RefCell<Option<Result<Option<String>, PlatformError>>>>;

impl Rig {
    fn hold_next_token_request(&self) -> futures::channel::oneshot::Sender<()> {
        let (release, hold) = futures::channel::oneshot::channel();
        self.harness
            .server()
            .identity
            .borrow_mut()
            .hold_token_request = Some(hold);
        release
    }
    fn spawn_token(&self) -> TokenSlot {
        let slot = Rc::new(std::cell::RefCell::new(None));
        let (out, session) = (slot.clone(), self.session.clone());
        self.harness.spawn(async move {
            *out.borrow_mut() = Some(session.token().await);
        });
        slot
    }
    fn sign_out(&mut self) {
        let session = self.session.clone();
        self.harness
            .run(async move { session.sign_out().await })
            .unwrap();
    }
    fn sign_in_as(&mut self, account: &str) {
        let start = self.begin();
        let callback = self
            .harness
            .server()
            .identity_authorize(&start.authorize_url, account);
        self.complete(&callback).unwrap();
    }
}

fn renewing_rig() -> Rig {
    let mut rig = rig();
    rig.harness.server().identity.borrow_mut().lifetime_secs = Some(120);
    rig.sign_in_as(ACCOUNT);
    rig.harness.platform.fake.advance(100_000);
    rig
}

#[test]
fn a_sign_out_during_a_renewal_stays_signed_out() {
    let mut rig = renewing_rig();
    let release = rig.hold_next_token_request();
    let token = rig.spawn_token();
    rig.harness.settle();
    assert!(
        token.borrow().is_none(),
        "the renewal is waiting at the provider"
    );
    rig.sign_out();
    assert_eq!(rig.identity().unwrap(), None, "signed out");
    let changes_after_sign_out = rig.changes.get();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(
        rig.identity().unwrap(),
        None,
        "the in-flight renewal wrote the signed-out session back"
    );
    assert_eq!(rig.saved_sessions(), 0);
    assert_eq!(
        rig.changes.get(),
        changes_after_sign_out,
        "a dropped renewal announces nothing"
    );
    // The reader that was renewing is told nobody is signed in, not given the old tokens.
    assert_eq!(token.borrow_mut().take().unwrap().unwrap(), None);
}

#[test]
fn sign_out_completes_while_a_renewal_is_held_at_the_provider() {
    let mut rig = renewing_rig();
    let _release = rig.hold_next_token_request();
    let token = rig.spawn_token();
    rig.harness.settle();
    let done = Rc::new(std::cell::Cell::new(None));
    let (flag, session) = (done.clone(), rig.session.clone());
    rig.harness.spawn(async move {
        flag.set(Some(session.sign_out().await));
    });
    rig.harness.settle();
    assert_eq!(done.take(), Some(Ok(())), "sign-out waited on the renewal");
    assert!(token.borrow().is_none(), "the renewal is still held");
    assert_eq!(rig.identity().unwrap(), None);
    assert_eq!(rig.saved_sessions(), 0);
}

#[test]
fn a_renewal_for_the_old_account_does_not_overwrite_a_new_sign_in() {
    let mut rig = renewing_rig();
    let release = rig.hold_next_token_request();
    let token = rig.spawn_token();
    rig.harness.settle();
    rig.sign_out();
    rig.sign_in_as(OTHER);
    assert_eq!(rig.identity().unwrap().as_deref(), Some(OTHER));
    let changes = rig.changes.get();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(
        rig.identity().unwrap().as_deref(),
        Some(OTHER),
        "the old account's renewal replaced the new sign-in without a change notice"
    );
    assert_eq!(rig.changes.get(), changes);
    // The reader gets the account that is signed in now, not the one it set out to renew.
    assert!(token.borrow_mut().take().unwrap().unwrap().is_some());
    assert_eq!(rig.saved_sessions(), 1);
}

#[test]
fn a_revoked_renewal_for_the_old_account_does_not_sign_out_the_new_one() {
    let mut rig = renewing_rig();
    let release = rig.hold_next_token_request();
    let _token = rig.spawn_token();
    rig.harness.settle();
    rig.sign_out();
    rig.sign_in_as(OTHER);
    // The old refresh token is no longer good by the time the provider answers.
    rig.harness.server().identity.borrow_mut().revoked = true;
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(
        rig.identity().unwrap().as_deref(),
        Some(OTHER),
        "invalid_grant for the old account's refresh token erased the new account's session"
    );
    assert_eq!(rig.saved_sessions(), 1);
}

#[test]
fn a_sign_out_during_the_code_exchange_cancels_the_sign_in() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    let release = rig.hold_next_token_request();
    let slot = Rc::new(std::cell::RefCell::new(None));
    let (out, session) = (slot.clone(), rig.session.clone());
    rig.harness.spawn(async move {
        *out.borrow_mut() = Some(session.complete_sign_in(&callback).await.map(|_| ()));
    });
    rig.harness.settle();
    rig.sign_out();
    let changes = rig.changes.get();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(*slot.borrow(), Some(Err(SignInError::Cancelled)));
    assert_eq!(
        rig.identity().unwrap(),
        None,
        "the exchange signed in after sign-out"
    );
    assert_eq!(rig.saved_sessions(), 0);
    assert_eq!(rig.changes.get(), changes);
}

#[test]
fn a_second_sign_in_cancels_a_renewal_of_the_same_account() {
    let mut rig = renewing_rig();
    let release = rig.hold_next_token_request();
    let token = rig.spawn_token();
    rig.harness.settle();
    // Signing in again, without signing out, replaces the tokens the renewal started from.
    rig.sign_in_as(ACCOUNT);
    let before = rig.saved_sessions();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(rig.saved_sessions(), before);
    assert!(token.borrow_mut().take().unwrap().unwrap().is_some());
}

#[test]
fn two_racing_completes_spend_the_state_once() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    let release = rig.hold_next_token_request();
    let slot = Rc::new(std::cell::RefCell::new(None));
    let (out, session, first) = (slot.clone(), rig.session.clone(), callback.clone());
    rig.harness.spawn(async move {
        *out.borrow_mut() = Some(session.complete_sign_in(&first).await.map(|_| ()));
    });
    rig.harness.settle();
    assert_eq!(
        rig.complete(&callback).unwrap_err(),
        SignInError::UnknownState
    );
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(*slot.borrow(), Some(Ok(())));
    assert_eq!(rig.token_requests(), ["authorization_code"]);
}

#[test]
fn concurrent_readers_renew_once() {
    let mut rig = renewing_rig();
    rig.harness.server().identity.borrow_mut().rotate_refresh = true;
    let release = rig.hold_next_token_request();
    let (a, b, c) = (rig.spawn_token(), rig.spawn_token(), rig.spawn_token());
    rig.harness.settle();
    release.send(()).unwrap();
    rig.harness.settle();
    let tokens: Vec<_> = [a, b, c]
        .iter()
        .map(|slot| slot.borrow_mut().take().unwrap().unwrap().unwrap())
        .collect();
    assert!(tokens.windows(2).all(|pair| pair[0] == pair[1]));
    assert_eq!(
        rig.token_requests(),
        ["authorization_code", "refresh_token"]
    );
}

// ---------------------------------------------------------------------------------------------
// Writes whose caller is gone, and what supersedes what.
// ---------------------------------------------------------------------------------------------

type SignInSlot = Rc<std::cell::RefCell<Option<Result<(), SignInError>>>>;

/// The subject of a JWT: whose token it is.
fn subject(token: &str) -> String {
    use base64::Engine;
    let payload = token.split('.').nth(1).unwrap();
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    claims["sub"].as_str().unwrap().to_owned()
}

impl Rig {
    fn spawn_complete(&self, callback: String) -> SignInSlot {
        let slot = SignInSlot::default();
        let (out, session) = (slot.clone(), self.session.clone());
        self.harness.spawn(async move {
            *out.borrow_mut() = Some(session.complete_sign_in(&callback).await.map(|_| ()));
        });
        slot
    }

    /// A callback for a sign-in as `account` that is not completed yet.
    fn callback_for(&self, account: &str) -> String {
        let start = self.begin();
        self.harness
            .server()
            .identity_authorize(&start.authorize_url, account)
    }

    /// Spawns `future` so that the test can drop it where it is waiting.
    fn spawn_droppable<T: 'static>(
        &mut self,
        future: impl std::future::Future<Output = T> + 'static,
    ) -> futures::future::AbortHandle {
        let (abort, registration) = futures::future::AbortHandle::new_pair();
        self.harness.spawn(async move {
            let _ = futures::future::Abortable::new(future, registration).await;
        });
        self.harness.settle();
        abort
    }

    fn drop_where_it_waits(&mut self, abort: futures::future::AbortHandle) {
        abort.abort();
        self.harness.settle();
    }

    /// Holds the next secure write; if its writer is dropped meanwhile the write is left over.
    fn hold_next_secure_write(&self) -> futures::channel::oneshot::Sender<()> {
        let (release, hold) = futures::channel::oneshot::channel();
        self.harness.server().state.borrow_mut().hold_secure_write = Some(hold);
        release
    }

    /// Finishes the writes whose writers were dropped, as the blocking write that kept running
    /// does.
    fn land_detached_writes(&mut self) -> usize {
        let parked = std::mem::take(
            &mut self
                .harness
                .server()
                .state
                .borrow_mut()
                .detached_secure_writes,
        );
        let landed = parked.len();
        for write in parked {
            let fake = self.harness.platform.fake.clone();
            self.harness
                .run(async move {
                    match write {
                        DetachedWrite::Write(writes) => {
                            fake.write(StorageArea::Secure, writes).await
                        }
                        DetachedWrite::Transaction(transaction) => {
                            fake.transaction(transaction).await.map(|_| ())
                        }
                    }
                })
                .unwrap();
        }
        landed
    }
}

#[test]
fn a_renewal_save_dropped_mid_write_does_not_land_after_a_sign_out() {
    let mut rig = renewing_rig();
    let _release = rig.hold_next_secure_write();
    let session = rig.session.clone();
    let reader = rig.spawn_droppable(async move { session.token().await });
    assert_eq!(
        rig.token_requests(),
        ["authorization_code", "refresh_token"]
    );
    rig.drop_where_it_waits(reader);
    rig.sign_out();
    let changes = rig.changes.get();
    assert_eq!(rig.land_detached_writes(), 1, "the save was not in flight");
    assert_eq!(
        rig.identity().unwrap(),
        None,
        "the late save signed back in after the sign-out"
    );
    assert_eq!(rig.saved_sessions(), 0);
    assert_eq!(rig.changes.get(), changes);
}

#[test]
fn an_ended_session_clear_dropped_mid_write_does_not_erase_a_newer_sign_in() {
    let mut rig = renewing_rig();
    rig.harness.server().identity.borrow_mut().revoked = true;
    let _release = rig.hold_next_secure_write();
    let session = rig.session.clone();
    let reader = rig.spawn_droppable(async move { session.token().await });
    rig.drop_where_it_waits(reader);
    rig.harness.server().identity.borrow_mut().revoked = false;
    rig.sign_in_as(OTHER);
    assert_eq!(rig.land_detached_writes(), 1, "the clear was not in flight");
    assert_eq!(
        rig.identity().unwrap().as_deref(),
        Some(OTHER),
        "the old session's late clear signed the new account out"
    );
}

#[test]
fn a_sign_out_dropped_mid_clear_still_cancels_a_sign_in_being_exchanged() {
    let mut rig = rig();
    let (_, callback) = rig.authorized();
    let release = rig.hold_next_token_request();
    let complete = rig.spawn_complete(callback);
    rig.harness.settle();
    let _held = rig.hold_next_secure_write();
    let session = rig.session.clone();
    let sign_out = rig.spawn_droppable(async move { session.sign_out().await });
    rig.drop_where_it_waits(sign_out);
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(*complete.borrow(), Some(Err(SignInError::Cancelled)));
    rig.land_detached_writes();
    assert_eq!(rig.identity().unwrap(), None);
}

#[test]
fn a_sign_in_as_another_account_without_a_sign_out_survives_a_held_renewal() {
    let mut rig = renewing_rig();
    let release = rig.hold_next_token_request();
    let token = rig.spawn_token();
    rig.harness.settle();
    rig.sign_in_as(OTHER);
    let changes = rig.changes.get();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(rig.identity().unwrap().as_deref(), Some(OTHER));
    assert_eq!(rig.saved_sessions(), 1);
    assert_eq!(rig.changes.get(), changes);
    let got = token.borrow_mut().take().unwrap().unwrap().unwrap();
    assert_eq!(
        subject(&got),
        OTHER,
        "the reader got the old account's token"
    );
    assert_eq!(rig.token().unwrap(), Some(got));
}

#[test]
fn a_sign_in_that_finishes_cancels_one_still_being_exchanged() {
    let mut rig = rig();
    let (first, second) = (rig.callback_for(ACCOUNT), rig.callback_for(OTHER));
    let release = rig.hold_next_token_request();
    let held = rig.spawn_complete(first);
    rig.harness.settle();
    rig.complete(&second).unwrap();
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(*held.borrow(), Some(Err(SignInError::Cancelled)));
    assert_eq!(rig.identity().unwrap().as_deref(), Some(OTHER));
    assert_eq!(rig.changes.get(), 1);
}

#[test]
fn a_revoked_background_renewal_does_not_cancel_a_sign_in_being_exchanged() {
    let mut rig = renewing_rig();
    let callback = rig.callback_for(OTHER);
    let release = rig.hold_next_token_request();
    let complete = rig.spawn_complete(callback);
    rig.harness.settle();
    rig.harness.server().identity.borrow_mut().revoked = true;
    assert_eq!(rig.token().unwrap(), None, "the old session ended");
    release.send(()).unwrap();
    rig.harness.settle();
    assert_eq!(*complete.borrow(), Some(Ok(())));
    assert_eq!(rig.identity().unwrap().as_deref(), Some(OTHER));
}
