//! The desktop's sign-in over a real loopback listener and the real native store, against a fake
//! identity provider. The platform below never hands a host action to the native one, so no
//! browser is ever started.

use std::{
    cell::Cell,
    io::{Read as _, Write as _},
    net::TcpStream,
    sync::{Arc, Mutex},
};

use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use futures::{StreamExt as _, channel::mpsc, stream::LocalBoxStream};
use serde_json::json;
use t3_client::platform::{
    HttpRequest, HttpResponse, SocketRequest, Storage, StorageArea, StorageKey, StorageTransaction,
    StorageWrite, WebSocket,
};
use t3_platform::{EphemeralSecretStore, NativeConfig, NativePlatform};

use super::*;

const ACCOUNT: &str = "user_desktop";
const ISSUER: &str = "https://clerk.test";
const CLIENT: &str = "oauth-client";
/// Long enough that a test only reaches it by failing.
const PATIENT: Duration = Duration::from_secs(60);

fn publishable_key() -> String {
    format!("pk_test_{}", STANDARD.encode("clerk.test$"))
}

fn environment(name: &str) -> Option<String> {
    match name {
        PUBLISHABLE_KEY => Some(publishable_key()),
        CLIENT_ID => Some(CLIENT.into()),
        _ => None,
    }
}

fn test_config(port: u16) -> ManagedAuthConfig {
    configuration(environment, BuiltValues::default(), port)
        .unwrap()
        .unwrap()
}

#[derive(Default)]
struct Provider {
    nonce: String,
    redirect_uri: String,
    /// The grant type of every token request.
    requests: Vec<String>,
    lifetime_secs: u64,
    issued: u64,
}

fn jwt(claims: serde_json::Value) -> String {
    format!(
        "e30.{}.sig",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    )
}

fn query(url: &str, name: &str) -> String {
    url::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default()
}

/// The native platform with the identity provider and the browser replaced.
struct TestPlatform {
    native: NativePlatform,
    provider: Arc<Mutex<Provider>>,
    browser: mpsc::UnboundedSender<String>,
    browser_fails: Cell<bool>,
}

impl TestPlatform {
    fn token_response(&self, request: &HttpRequest) -> HttpResponse {
        assert_eq!(request.method, "POST");
        assert_eq!(request.url, format!("{ISSUER}/oauth/token"));
        let form: std::collections::BTreeMap<String, String> =
            url::form_urlencoded::parse(&request.body)
                .into_owned()
                .collect();
        let mut provider = self.provider.lock().unwrap();
        provider.requests.push(form["grant_type"].clone());
        assert_eq!(form["client_id"], CLIENT);
        if form["grant_type"] == "authorization_code" {
            assert_eq!(form["code"], "the-code");
            assert_eq!(form["redirect_uri"], provider.redirect_uri);
        }
        provider.issued += 1;
        let now = self.native.now_epoch_ms() / 1000;
        let lifetime = match provider.lifetime_secs {
            0 => 3600,
            seconds => seconds,
        };
        let body = json!({
            "access_token": jwt(json!({"sub": ACCOUNT, "exp": now + lifetime, "jti": provider.issued})),
            "token_type": "Bearer",
            "refresh_token": "the-refresh-token",
            "id_token": jwt(json!({"iss": ISSUER, "aud": CLIENT, "sub": ACCOUNT, "exp": now + 3600, "nonce": provider.nonce})),
        });
        HttpResponse {
            status: 200,
            headers: Default::default(),
            body: serde_json::to_vec(&body).unwrap(),
        }
    }
}

impl Storage for TestPlatform {
    fn get(&self, area: StorageArea, key: StorageKey) -> HostFuture<'_, Option<Vec<u8>>> {
        self.native.get(area, key)
    }
    fn write(&self, area: StorageArea, writes: Vec<StorageWrite>) -> HostFuture<'_, ()> {
        self.native.write(area, writes)
    }
    fn list(&self, area: StorageArea, namespace: String) -> HostFuture<'_, Vec<StorageKey>> {
        self.native.list(area, namespace)
    }
    fn transaction(&self, transaction: StorageTransaction) -> HostFuture<'_, bool> {
        self.native.transaction(transaction)
    }
}

impl Platform for TestPlatform {
    fn now_epoch_ms(&self) -> u64 {
        self.native.now_epoch_ms()
    }
    fn monotonic_ms(&self) -> u64 {
        self.native.monotonic_ms()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, PlatformError> {
        self.native.random_bytes(length)
    }
    fn sleep(&self, milliseconds: u64) -> LocalBoxFuture<'_, ()> {
        self.native.sleep(milliseconds)
    }
    fn yield_to_host(&self) -> LocalBoxFuture<'_, ()> {
        self.native.yield_to_host()
    }
    fn events(&self) -> LocalBoxStream<'static, PlatformEvent> {
        self.native.events()
    }
    fn external_url_surface(&self) -> t3_client::persistence::external_links::ExternalUrlSurface {
        self.native.external_url_surface()
    }
    fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        futures::future::ready(Ok(self.token_response(&request))).boxed_local()
    }
    fn websocket(&self, _request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        futures::future::ready(Err(PlatformError::Unsupported("no socket".into()))).boxed_local()
    }
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        let reply = match action {
            HostAction::OpenUrl(url) => {
                let mut provider = self.provider.lock().unwrap();
                provider.nonce = query(&url, "nonce");
                provider.redirect_uri = query(&url, "redirect_uri");
                drop(provider);
                self.browser.unbounded_send(url).unwrap();
                if self.browser_fails.get() {
                    Err(PlatformError::Unsupported("no browser".into()))
                } else {
                    Ok(HostReply::Unit)
                }
            }
            _ => Err(PlatformError::Unsupported("not in this test".into())),
        };
        futures::future::ready(reply).boxed_local()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap()
}

fn native_config(dir: &tempfile::TempDir) -> NativeConfig {
    NativeConfig::new(dir.path(), Box::new(EphemeralSecretStore::default()))
}

/// Fails rather than hangs when a sign-in never ends.
fn run<T>(runtime: &tokio::runtime::Runtime, future: impl std::future::Future<Output = T>) -> T {
    runtime
        .block_on(async { tokio::time::timeout(PATIENT / 2, future).await })
        .expect("the sign-in never ended")
}

struct Rig {
    runtime: tokio::runtime::Runtime,
    platform: Rc<TestPlatform>,
    account: Rc<CloudAccount>,
    /// The authorize URLs the shell opened.
    opened: mpsc::UnboundedReceiver<String>,
    changes: Rc<Cell<usize>>,
    _dir: tempfile::TempDir,
}

fn rig_with(port: u16, wait: Duration) -> Rig {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    let native = runtime
        .block_on(NativePlatform::open(native_config(&dir)))
        .unwrap();
    let (browser, opened) = mpsc::unbounded();
    let platform = Rc::new(TestPlatform {
        native,
        provider: Arc::default(),
        browser,
        browser_fails: Cell::new(false),
    });
    let changes = Rc::new(Cell::new(0));
    let counter = changes.clone();
    let account = Rc::new(CloudAccount::new(
        platform.clone(),
        test_config(port),
        port,
        wait,
        Rc::new(move || counter.set(counter.get() + 1)),
    ));
    Rig {
        runtime,
        platform,
        account,
        opened,
        changes,
        _dir: dir,
    }
}

fn rig() -> Rig {
    rig_with(0, PATIENT)
}

/// The port of the return address an authorize URL asks for.
fn return_port(authorize_url: &str) -> u16 {
    url::Url::parse(&query(authorize_url, "redirect_uri"))
        .unwrap()
        .port()
        .unwrap()
}

/// What the provider redirects the browser to once the user signed in.
fn return_target(authorize_url: &str) -> String {
    format!(
        "/callback?code=the-code&state={}",
        query(authorize_url, "state")
    )
}

/// Sends `request` and reads until the listener closes. The listener has its own thread, so this
/// may block the one the sign-in is polled on.
fn send(port: u16, request: &[u8]) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(PATIENT)).unwrap();
    // A refused oversized request may be answered before all of it is written.
    let _ = stream.write_all(request);
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    String::from_utf8_lossy(&response).into_owned()
}

fn get(port: u16, target: &str) -> String {
    send(
        port,
        format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes(),
    )
}

fn status(response: &str) -> &str {
    response.lines().next().unwrap_or_default()
}

fn closed(port: u16) -> bool {
    TcpStream::connect(("127.0.0.1", port))
        .is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
}

fn reply(rig: &Rig, action: HostAction) -> Option<String> {
    let answer = rig.account.host_action(&action).unwrap();
    match rig.runtime.block_on(answer).unwrap() {
        HostReply::Text(text) => text,
        _ => panic!("not a text reply"),
    }
}

/// Signs in, the browser visiting the return as soon as it is opened.
fn sign_in(rig: &mut Rig) -> (u16, String, Result<SignInOutcome, CloudSignInError>) {
    let Rig {
        runtime,
        account,
        opened,
        ..
    } = rig;
    run(runtime, async {
        let (outcome, (port, page)) = futures::join!(account.sign_in(), async {
            let url = opened.next().await.unwrap();
            assert!(url.starts_with("https://clerk.test/oauth/authorize?"));
            let port = return_port(&url);
            (port, get(port, &return_target(&url)))
        });
        (port, page, outcome)
    })
}

#[test]
fn a_browser_sign_in_returns_through_the_loopback_listener() {
    let mut rig = rig();
    assert_eq!(reply(&rig, HostAction::CloudIdentity), None);
    let (port, page, outcome) = sign_in(&mut rig);
    let outcome = outcome.unwrap();
    assert_eq!(outcome.redirect, "/settings/connections");
    assert_eq!(status(&page), "HTTP/1.1 200 OK");
    assert!(page.contains("Cache-Control: no-store"));
    assert!(!page.contains("the-code"), "the page echoes the code");
    assert!(closed(port), "the return address is still open");
    assert_eq!(rig.changes.get(), 1);
    assert_eq!(
        reply(&rig, HostAction::CloudIdentity).as_deref(),
        Some(ACCOUNT)
    );
    assert_eq!(
        reply(&rig, HostAction::CloudToken).as_deref(),
        Some(outcome.session.access_token())
    );
    assert_eq!(
        rig.platform.provider.lock().unwrap().requests,
        ["authorization_code"]
    );

    let sign_out = rig.account.host_action(&HostAction::CloudSignOut).unwrap();
    assert!(matches!(
        rig.runtime.block_on(sign_out),
        Ok(HostReply::Unit)
    ));
    assert_eq!(reply(&rig, HostAction::CloudIdentity), None);
    assert_eq!(reply(&rig, HostAction::CloudToken), None);
    assert_eq!(rig.changes.get(), 2);
}

/// The renewal writes on the condition of what it loaded, which the native store has to agree
/// with for the secure area.
#[test]
fn a_session_near_expiry_is_renewed_in_the_native_store() {
    let mut rig = rig();
    rig.platform.provider.lock().unwrap().lifetime_secs = 30;
    let first = sign_in(&mut rig).2.unwrap();
    let renewed = reply(&rig, HostAction::CloudToken).unwrap();
    assert_ne!(renewed, first.session.access_token());
    assert_eq!(
        rig.platform.provider.lock().unwrap().requests,
        ["authorization_code", "refresh_token"],
        "the renewal was not saved the first time"
    );
}

#[test]
fn only_this_sign_ins_return_is_accepted_and_only_once() {
    let mut rig = rig();
    let Rig {
        runtime,
        account,
        opened,
        platform,
        ..
    } = &mut rig;
    let outcome = run(runtime, async {
        let (outcome, ()) = futures::join!(account.sign_in(), async {
            let url = opened.next().await.unwrap();
            let port = return_port(&url);
            let target = return_target(&url);
            // A browser's spare connection that never says anything holds nothing up: others
            // are answered while it is still open.
            let mut idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
            assert_eq!(status(&get(port, "/favicon.ico")), "HTTP/1.1 404 Not Found");
            idle.set_nonblocking(true).unwrap();
            assert!(
                idle.read(&mut [0])
                    .is_err_and(|error| error.kind() == std::io::ErrorKind::WouldBlock),
                "the silent connection was waited for first"
            );
            for forged in [
                "/callback?code=the-code",
                "/callback?code=the-code&state=forged",
                "/callback?error=access_denied&state=",
            ] {
                assert_eq!(
                    status(&get(port, forged)),
                    "HTTP/1.1 400 Bad Request",
                    "{forged}"
                );
            }
            let post = format!("POST {target} HTTP/1.1\r\n\r\n");
            assert_eq!(
                status(&send(port, post.as_bytes())),
                "HTTP/1.1 405 Method Not Allowed"
            );
            // The real return, but with a head past the limit. The refusal can be lost to the
            // reset that follows unread bytes; it is never taken.
            let huge = format!(
                "GET {target} HTTP/1.1\r\nCookie: {}\r\n\r\n",
                "a".repeat(64 * 1024)
            );
            let refused = send(port, huge.as_bytes());
            assert!(
                refused.is_empty() || status(&refused).contains("431"),
                "{}",
                status(&refused)
            );
            assert!(platform.provider.lock().unwrap().requests.is_empty());
            // A connection already open when the return is taken cannot deliver it again.
            let mut second = TcpStream::connect(("127.0.0.1", port)).unwrap();
            second.set_read_timeout(Some(PATIENT)).unwrap();
            // Cookies of other `127.0.0.1` applications come along and are no reason to refuse.
            let real = format!(
                "GET {target} HTTP/1.1\r\nCookie: {}\r\n\r\n",
                "a".repeat(16 * 1024)
            );
            assert_eq!(status(&send(port, real.as_bytes())), "HTTP/1.1 200 OK");
            let _ = second.write_all(format!("GET {target} HTTP/1.1\r\n\r\n").as_bytes());
            let mut answer = Vec::new();
            let _ = second.read_to_end(&mut answer);
            assert!(answer.is_empty(), "a second return was answered");
            assert!(closed(port), "the return address is still open");
        });
        outcome
    });
    outcome.unwrap();
    assert_eq!(
        platform.provider.lock().unwrap().requests,
        ["authorization_code"]
    );
}

#[test]
fn the_wait_ends_at_its_deadline_and_closes_the_address() {
    let mut rig = rig_with(0, Duration::from_millis(200));
    let outcome = run(&rig.runtime, rig.account.sign_in());
    assert!(matches!(outcome, Err(CloudSignInError::TimedOut)));
    let url = rig.opened.try_recv().unwrap();
    assert!(closed(return_port(&url)));
    assert_eq!(rig.changes.get(), 0);
    // The sign-in is cancelled with it: its return is not accepted later.
    let late = format!("{}{}", "http://127.0.0.1:1", return_target(&url));
    assert!(
        rig.runtime
            .block_on(rig.account.session.complete_sign_in(&late))
            .is_err_and(|error| error == SignInError::UnknownState)
    );
}

#[test]
fn signing_out_gives_up_a_waiting_sign_in_and_frees_the_address() {
    let mut rig = rig();
    let Rig {
        runtime,
        account,
        opened,
        ..
    } = &mut rig;
    let port = run(runtime, async {
        let (outcome, port) = futures::join!(account.sign_in(), async {
            let url = opened.next().await.unwrap();
            account.sign_out().await.unwrap();
            return_port(&url)
        });
        assert!(matches!(outcome, Err(CloudSignInError::Cancelled)));
        port
    });
    assert!(closed(port));
    std::net::TcpListener::bind(("127.0.0.1", port)).unwrap();
}

#[test]
fn a_second_sign_in_replaces_the_first_on_the_same_address() {
    // A registered redirect URI names one port, so both attempts need it.
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut rig = rig_with(port, PATIENT);
    let Rig {
        runtime,
        account,
        opened,
        ..
    } = &mut rig;
    run(runtime, async {
        let (first, second) = futures::join!(account.sign_in(), async {
            opened.next().await.unwrap();
            let (second, _) = futures::join!(account.sign_in(), async {
                let url = opened.next().await.unwrap();
                assert_eq!(return_port(&url), port);
                get(port, &return_target(&url))
            });
            second
        });
        assert!(matches!(first, Err(CloudSignInError::Cancelled)));
        second.unwrap();
    });
}

#[test]
fn a_taken_port_fails_the_sign_in_without_opening_a_browser() {
    let taken = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut rig = rig_with(taken.local_addr().unwrap().port(), PATIENT);
    let outcome = run(&rig.runtime, rig.account.sign_in());
    assert!(matches!(outcome, Err(CloudSignInError::Listen(_))));
    assert!(rig.opened.try_recv().is_err());
}

#[test]
fn a_browser_that_does_not_open_ends_the_sign_in() {
    let mut rig = rig();
    rig.platform.browser_fails.set(true);
    let outcome = run(&rig.runtime, rig.account.sign_in());
    assert!(matches!(outcome, Err(CloudSignInError::Browser(_))));
    let url = rig.opened.try_recv().unwrap();
    assert!(closed(return_port(&url)));
}

#[test]
fn dropping_the_sign_in_closes_the_address() {
    let mut rig = rig();
    let Rig {
        runtime,
        account,
        opened,
        ..
    } = &mut rig;
    let port = run(runtime, async {
        let waiting = std::pin::pin!(account.sign_in());
        match futures::future::select(waiting, opened.next()).await {
            futures::future::Either::Right((url, _dropped_with_this_block)) => {
                return_port(&url.unwrap())
            }
            futures::future::Either::Left(_) => panic!("the sign-in did not wait"),
        }
    });
    assert!(closed(port));
}

#[test]
fn the_platform_answers_the_cloud_actions_through_the_shell_host() {
    let runtime = runtime();
    let dir = tempfile::tempdir().unwrap();
    t3_ui::runtime::client::install_shell_host(|| shell_host(test_config(0), 0, PATIENT));
    let platform = runtime
        .block_on(t3_ui::runtime::client::open_native(native_config(&dir)))
        .unwrap();
    let mut events = platform.events();
    let host = |action| runtime.block_on(platform.host(action));
    assert!(matches!(
        host(HostAction::CloudIdentity),
        Ok(HostReply::Text(None))
    ));
    assert!(matches!(
        host(HostAction::CloudToken),
        Ok(HostReply::Text(None))
    ));
    // Everything else is as without an extension. `CloudSignIn` is not asked here: this is the
    // real platform, which would start a browser.
    assert!(matches!(
        host(HostAction::PrimaryBearer),
        Err(PlatformError::Unsupported(_))
    ));
    assert!(matches!(
        host(HostAction::CloudSignOut),
        Ok(HostReply::Unit)
    ));
    // The sign-out announced itself before it answered; the store's own events come first.
    let announced = std::iter::from_fn(|| events.next().now_or_never().flatten())
        .any(|event| matches!(event, PlatformEvent::CredentialsChanged));
    assert!(announced, "no CredentialsChanged");
}

#[test]
fn t3_connect_is_off_until_configured_and_the_environment_wins() {
    let none = |_: &str| None;
    assert!(matches!(
        configuration(none, BuiltValues::default(), LOOPBACK_PORT),
        Ok(None)
    ));
    let blank = |_: &str| Some("  ".to_owned());
    assert!(matches!(
        configuration(blank, BuiltValues::default(), LOOPBACK_PORT),
        Ok(None)
    ));
    let half = |name: &str| (name == CLIENT_ID).then(|| CLIENT.to_owned());
    assert!(configuration(half, BuiltValues::default(), LOOPBACK_PORT).is_err());

    let key = publishable_key();
    let built = BuiltValues {
        publishable_key: Some(&key),
        client_id: Some("built-client"),
    };
    let client_of = |config: ManagedAuthConfig| {
        let session = ManagedSession::new(rig().platform, Some(config), Rc::new(|| {}));
        let start = session
            .begin_sign_in("http://127.0.0.1:34338/callback", None)
            .unwrap();
        assert!(start.authorize_url.starts_with(ISSUER));
        // The configured port is the only one a sign-in may return to.
        assert!(
            session
                .begin_sign_in("http://127.0.0.1:1/callback", None)
                .is_err()
        );
        query(&start.authorize_url, "client_id")
    };
    let from_build = configuration(none, built, LOOPBACK_PORT).unwrap().unwrap();
    assert_eq!(client_of(from_build), "built-client");
    let from_environment = configuration(half, built, LOOPBACK_PORT).unwrap().unwrap();
    assert_eq!(client_of(from_environment), CLIENT);
}
