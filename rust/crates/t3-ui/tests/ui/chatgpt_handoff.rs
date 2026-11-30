//! The managed ChatGPT account handoff through the production Providers and welcome routes:
//! a remote machine signed in through this computer. Both machines are fake T3 servers and
//! links go to the fake platform, so nothing reaches OpenAI or any network.

use std::{
    cell::RefCell,
    collections::{BTreeMap, VecDeque},
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    services::providers::TestCallKind,
    testing::environment::FakeEnvironment,
    types::EnvironmentId,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

const PRIMARY: &str = "this-computer";
const TARGET: &str = "remote-machine";
const HANDOFF: &str = "provider.chatgpt.handoff.subscribe";
const RECONNECT_PROFILE: &str = "provider.chatgpt.reconnect-profile";
const IMPORT: &str = "provider.chatgpt.import-profile";
const INSTALL_FOLLOW: &str = "provider.install.subscribe";
const INSTALL_START: &str = "provider.install.start";
const INSTALL_CANCEL: &str = "provider.install.cancel";
const AUTH_FOLLOW: &str = "provider.auth.subscribe";
const AUTH_START: &str = "provider.auth.start";
const REFRESH: &str = "server.refreshProviders";
const STALE: &str = "Connection or selection changed. Review and try again.";
const LOST: &str = "Connection lost. The change may not have applied.";
const SIGN_IN_PAGE: &str = "https://auth.openai.test/authorize";

#[derive(Clone, Default)]
struct Dump {
    primary: BTreeMap<&'static str, Vec<Value>>,
    target: BTreeMap<&'static str, Vec<Value>>,
    opened: Vec<String>,
    /// For each handoff subscription made, whether the client has dropped it.
    handoffs_dropped: Vec<bool>,
}

static DUMPS: Mutex<BTreeMap<u32, Dump>> = Mutex::new(BTreeMap::new());

#[derive(Clone, PartialEq, Props)]
struct Fixture {
    probe: u32,
    scenario: String,
}

fn auth_state(phase: &str, methods: Value) -> Value {
    json!({
        "instanceId":"codex", "phase":phase,
        "flowId": (phase == "waiting").then_some("flow"),
        "authorizationUrl":null, "expiresAt":null, "message":null, "methods":methods,
        "interaction": (phase == "waiting").then(|| {
            json!({"type":"browser","id":"browser","url":SIGN_IN_PAGE,"requiresConsent":false})
        })
    })
}

fn method(id: &str, name: &str, email: Option<&str>) -> Value {
    let mut method = json!({"id":id,"name":name,"description":null,"type":"agent"});
    if let Some(email) = email {
        method["accountEmail"] = json!(email);
    }
    method
}

fn finished() -> Value {
    json!({"phase":"finished","profile":{
        "registration":{"clientId":"oaiapp_fixture","idTokenHint":"secret-id-hint"},
        "credentials":{
            "clientId":"oaiapp_fixture","accessToken":"secret-access","refreshToken":"secret-refresh",
            "idToken":"secret-identity","issuer":"https://auth.openai.test","expiresAt":4102444800000_u64,
            "earliestRefreshAt":null,"scopes":["openid"],"subject":"subject","email":"dana@example.com"
        }
    }})
}

fn install(phase: &str, installed: Option<&str>) -> Value {
    json!({
        "driver":"codex", "phase":phase,
        "operationId": (phase == "downloading").then_some("install-operation"),
        "downloadedBytes":1_000_000, "totalBytes":3_000_000,
        "version":"2.0.0", "installedVersion":installed, "canRemove":false, "message":null
    })
}

struct Streams {
    handoffs: Vec<mpsc::UnboundedSender<Value>>,
    installs: Vec<mpsc::UnboundedSender<Value>>,
    imports: VecDeque<oneshot::Sender<Result<Value, Value>>>,
}

fn environment(id: &str, origin: &str, label: &str, spawner: &Spawner) -> FakeEnvironment {
    let server = FakeEnvironment::at_origin(id, origin, spawner.clone());
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "providers:manage",
        "settings:write",
    ]);
    server.set_label(label);
    let label = label.to_owned();
    server.edit_config(move |config| {
        config["environment"]["label"] = json!(label);
        config["environment"]["platform"]["os"] = json!("linux");
        config["providers"] = json!([]);
    });
    for (method, kind) in [
        (HANDOFF, TestCallKind::Stream),
        (INSTALL_FOLLOW, TestCallKind::Stream),
        (AUTH_FOLLOW, TestCallKind::Stream),
        (RECONNECT_PROFILE, TestCallKind::Unary),
        (IMPORT, TestCallKind::Unary),
        (INSTALL_START, TestCallKind::Unary),
        (INSTALL_CANCEL, TestCallKind::Unary),
        (AUTH_START, TestCallKind::Unary),
        (REFRESH, TestCallKind::Unary),
    ] {
        server.register(method, kind);
    }
    server
}

#[component]
fn Handoff(props: Fixture) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let welcome = props.scenario.starts_with("welcome");
    provide_context(Navigator::new(Route::Settings(SettingsPage::Providers)));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let primary = environment(PRIMARY, "http://localhost:3499", "This computer", &spawner);
    let target = environment(TARGET, "https://server.test", "Remote machine", &spawner);
    let installing = props.scenario.ends_with("install");
    let saved = props.scenario == "saved";
    target.edit_config(move |config| {
        config["providers"] = json!([{
            "instanceId":"codex","driver":"codex","displayName":"Fixture Codex","enabled":true,
            "installed":true,"version":"1.0.0","status":"warning","auth":{"status":"unauthenticated"},
            "checkedAt":"2026-11-21T00:00:00.000Z",
            "setup":{"canAuthenticate":true,"canInstall":installing},
            "models":[],"slashCommands":[],"skills":[]
        }]);
        config["settings"]["providerInstances"] = json!({
            "codex":{"driver":"codex","enabled":true,"config":{"setupMode":"managed"}}
        });
    });
    let methods = if saved {
        json!([
            method("chatgpt", "ChatGPT", Some("saved@example.com")),
            method(
                "chatgpt-profile:oaiapp_saved",
                "saved@example.com · Work",
                None
            ),
        ])
    } else {
        json!([method("chatgpt", "ChatGPT", None)])
    };
    for _ in 0..4 {
        target.stream_snapshot(AUTH_FOLLOW, vec![auth_state("idle", methods.clone())]);
        target.reply(REFRESH, Ok(json!({"providers":[]})));
        target.reply(RECONNECT_PROFILE, Ok(Value::Null));
    }
    let streams = Rc::new(RefCell::new(Streams {
        handoffs: (0..3).map(|_| primary.stream_updates(HANDOFF)).collect(),
        installs: Vec::new(),
        imports: (0..3).map(|_| target.defer_reply(IMPORT)).collect(),
    }));
    if installing {
        // The runtime row follows the install first, then the sign-in.
        streams.borrow_mut().installs = (0..2)
            .map(|_| target.stream_updates(INSTALL_FOLLOW))
            .collect();
        for sender in &streams.borrow().installs {
            let _ = sender.unbounded_send(install("idle", None));
        }
        target.reply(INSTALL_START, Ok(install("downloading", None)));
        target.reply(INSTALL_CANCEL, Ok(install("cancelled", None)));
    } else {
        for _ in 0..4 {
            target.stream_snapshot(INSTALL_FOLLOW, vec![install("idle", Some("2.0.0"))]);
        }
    }

    let platform = primary.platform().with_environment(&target);
    let links = platform.fake.clone();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let runtime = Rt::new(store.clone(), Rc::new(client.clone()), Choice::Client);
    if !welcome {
        provide_context(runtime);
        provide_context(t3_ui::runtime::services::links::link_opener(&client));
    }

    let connecting = client.clone();
    let pairings = (primary.pairing(), target.pairing());
    let paired = signal(false);
    spawner(
        async move {
            connecting.restore().await.expect("restore");
            let first = connecting
                .pair(pairings.0)
                .await
                .expect("pair this computer");
            connecting
                .pair(pairings.1)
                .await
                .expect("pair the remote machine");
            connecting.supply_test_primary_route(&first);
            paired.set(true);
        }
        .boxed_local(),
    );

    let note = signal(String::new());
    for (chord, environment, text) in [
        ("ctrl+shift+d", TARGET, "Target reconnected"),
        ("ctrl+shift+e", PRIMARY, "Primary reconnected"),
    ] {
        let (runtime, spawn) = (client.clone(), spawner.clone());
        on_key(chord, move |_| {
            let runtime = runtime.clone();
            spawn(
                async move {
                    let id = EnvironmentId(environment.into());
                    let mut changes = runtime.store().subscribe_environment(&id);
                    let prior = runtime.store().snapshot().environments[&id].session;
                    runtime.reconnect(&id).await.expect("reconnect");
                    while changes.next().await.is_some() {
                        if runtime.store().snapshot().environments[&id].session != prior
                            && runtime
                                .client(&id)
                                .and_then(|client| client.session())
                                .is_some()
                        {
                            note.set(text.into());
                            break;
                        }
                    }
                }
                .boxed_local(),
            );
        });
    }
    for (chord, frame) in [
        (
            "ctrl+shift+a",
            json!({"phase":"auth","state":auth_state(
                "waiting",
                if saved {
                    json!([method(
                        "chatgpt-profile:oaiapp_saved",
                        "saved@example.com · Work",
                        Some("saved@example.com")
                    )])
                } else {
                    json!([method("chatgpt", "ChatGPT", None)])
                }
            )}),
        ),
        ("ctrl+shift+b", finished()),
        (
            "ctrl+shift+c",
            json!({"phase":"auth","state":auth_state("failed", json!([]))}),
        ),
        ("ctrl+shift+i", {
            let mut state = auth_state("verifying", json!([]));
            state["message"] = json!("Checking your ChatGPT plan.");
            json!({"phase":"auth","state":state})
        }),
    ] {
        let (streams, primary) = (streams.clone(), primary.clone());
        on_key(chord, move |_| {
            let current = primary.calls(HANDOFF).len();
            let streams = streams.borrow();
            let _ = streams.handoffs[current - 1].unbounded_send(frame.clone());
        });
    }
    {
        let (streams, primary) = (streams.clone(), primary.clone());
        on_key("ctrl+shift+j", move |_| {
            let current = primary.calls(HANDOFF).len();
            streams.borrow().handoffs[current - 1].close_channel();
        });
    }
    for (chord, answer) in [
        ("ctrl+shift+f", Ok(auth_state("succeeded", json!([])))),
        (
            "ctrl+shift+h",
            Err(json!({
                "_tag":"ProviderSetupError","instanceId":"codex","operation":"import",
                "detail":"The destination refused this connection."
            })),
        ),
    ] {
        let streams = streams.clone();
        on_key(chord, move |_| {
            if let Some(reply) = streams.borrow_mut().imports.pop_front() {
                let _ = reply.send(answer.clone());
            }
        });
    }
    {
        let streams = streams.clone();
        on_key("ctrl+shift+k", move |_| {
            if let Some(sender) = streams.borrow().installs.last() {
                let _ = sender.unbounded_send(install("downloading", None));
            }
        });
    }
    {
        let store = store.clone();
        on_key("ctrl+shift+l", move |_| {
            let id = EnvironmentId(TARGET.into());
            let snapshot = store.snapshot();
            let environment = &snapshot.environments[&id];
            let mut config = environment.config.as_deref().expect("config").clone();
            config.providers.0[0].auth.status =
                t3_contracts::server::ServerProviderAuthStatus::Authenticated;
            assert!(store.set_config(&id, environment.session, config));
        });
    }
    let probe = props.probe;
    {
        let (primary, target, streams) = (primary.clone(), target.clone(), streams.clone());
        on_key("ctrl+shift+u", move |_| {
            let methods = [
                HANDOFF,
                RECONNECT_PROFILE,
                IMPORT,
                INSTALL_START,
                INSTALL_CANCEL,
                AUTH_START,
                REFRESH,
            ];
            let dropped = streams
                .borrow()
                .handoffs
                .iter()
                .take(primary.calls(HANDOFF).len())
                .map(mpsc::UnboundedSender::is_closed)
                .collect();
            DUMPS.lock().expect("dumps").insert(
                probe,
                Dump {
                    primary: methods.map(|m| (m, primary.calls(m))).into(),
                    target: methods.map(|m| (m, target.calls(m))).into(),
                    opened: links.opened_urls(),
                    handoffs_dropped: dropped,
                },
            );
        });
    }

    let screen_client = client.clone();
    // The production app tree: the welcome route, resumed for the remote machine.
    if welcome {
        return view()
            .w_full()
            .h_full()
            .child(t3_ui::app::app_tree(runtime, Route::Welcome, move || {
                t3_ui::app::provide_client_services(&screen_client);
                provide_context(t3_ui::screens::onboarding::welcome::Onboarding::new(
                    &screen_client,
                ));
                t3_ui::state::url::UrlState::install(
                    t3_ui::state::url::Location::parse("/welcome#agents:remote-machine"),
                    t3_ui::state::nav::navigator(),
                    Rc::new(crate::pr_1::StaticUrl),
                );
            }))
            .child(text(move || SharedString::from(note.get())))
            .into_element();
    }
    t3_ui::ui::toast::toast_provider(
        view()
            .w_full()
            .h_full()
            .child(dynamic(move || {
                paired.get().then(|| {
                    untracked(|| shell::screen_for(SettingsPage::Providers, &screen_client))
                })
            }))
            .child(text(move || SharedString::from(note.get())))
            .child(t3_ui::ui::confirm::confirm_dialog_host()),
        t3_ui::ui::toast::Position::TopRight,
    )
    .into_element()
}

struct App {
    app: Headless,
    probe: u32,
}

impl App {
    fn mount(scenario: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let probe = NEXT.fetch_add(1, Ordering::Relaxed);
        let scenario = scenario.to_owned();
        let config = EngineConfig {
            ui_sets: t3_ui::registries(),
            viewport: size(px(1280.0), px(1400.0)),
            ..EngineConfig::new(Root::new::<Handoff>(move || Fixture {
                probe,
                scenario: scenario.clone(),
            }))
        };
        Self {
            app: Headless::start(config).expect("handoff harness"),
            probe,
        }
    }

    /// Providers settings of the remote machine.
    fn settings(scenario: &str) -> Self {
        let mut this = Self::mount(scenario);
        this.press("role:button[Environment scope: This computer]");
        this.press("role:menuitemradio[Remote machine]");
        this.wait("role:button[/^(Continue with ChatGPT|Reconnect account)$/]");
        this
    }

    /// The welcome page setting up the remote machine, with its Codex card open.
    fn welcome(scenario: &str) -> Self {
        let mut this = Self::mount(scenario);
        this.press("role:button[Set up: Fixture Codex]");
        this.wait("role:button[Use existing CLI]");
        this
    }

    fn wait(&mut self, selector: &str) {
        if let Err(error) = self.app.wait_for(selector) {
            panic!(
                "{selector}: {error}; screen: {:?}",
                self.app.screen().texts()
            );
        }
    }

    fn press(&mut self, selector: &str) {
        self.wait(selector);
        if let Err(error) = self.app.press(selector) {
            panic!(
                "{selector}: {error}; screen: {:?}",
                self.app.screen().texts()
            );
        }
    }

    fn key(&mut self, chord: &str) {
        self.app.press_key(chord).expect("fixture key");
    }

    fn dump(&mut self) -> Dump {
        self.key("ctrl+shift+u");
        DUMPS.lock().expect("dumps")[&self.probe].clone()
    }

    fn shows(&mut self, text: &str) -> bool {
        self.app.screen().shows(text)
    }

    fn assert_no_secret(&mut self) {
        let texts = format!("{:?}", self.app.screen().texts());
        assert!(!texts.contains("secret-"), "{texts}");
    }

    /// Starts the handoff and brings it to the browser step.
    fn waiting(&mut self) {
        self.press("role:button[Continue with ChatGPT]");
        self.wait("role:button[Signing in...]");
        self.key("ctrl+shift+a");
        self.wait("role:button[Open sign-in page]");
    }
}

fn starting_input(dump: &Dump) -> &Value {
    &dump.primary[HANDOFF][0]
}

#[test]
fn the_handoff_starts_on_this_computer_for_the_remote_machine() {
    let mut app = App::settings("");
    assert!(app.shows("Use your ChatGPT subscription."));
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    let dump = app.dump();
    assert_eq!(
        dump.target[RECONNECT_PROFILE],
        [json!({"instanceId":"codex","methodId":"chatgpt"})]
    );
    let input = starting_input(&dump);
    assert_eq!(input["instanceId"], "codex");
    assert_eq!(input["environmentId"], TARGET);
    assert_eq!(input["profile"], Value::Null);
    assert!(input["attemptId"].as_str().is_some_and(|id| !id.is_empty()));
    assert!(dump.target[HANDOFF].is_empty());
    assert!(dump.target[AUTH_START].is_empty() && dump.primary[AUTH_START].is_empty());
}

#[test]
fn progress_follows_the_primary_and_opens_the_page_once() {
    let mut app = App::settings("saved");
    app.press("role:button[Reconnect account]");
    app.wait("saved@example.com · Work");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Signing in...]");
    app.key("ctrl+shift+a");
    app.wait("Continue as saved@example.com on OpenAI.");
    assert_eq!(
        app.dump().target[RECONNECT_PROFILE],
        [json!({"instanceId":"codex","methodId":"chatgpt-profile:oaiapp_saved"})]
    );
    assert_eq!(app.dump().opened, [SIGN_IN_PAGE]);
    app.press("role:button[Open sign-in page]");
    assert_eq!(app.dump().opened, [SIGN_IN_PAGE, SIGN_IN_PAGE]);
    app.key("ctrl+shift+a");
    assert_eq!(app.dump().opened.len(), 2, "a repeated frame opens nothing");
    app.key("ctrl+shift+i");
    app.wait("Checking your ChatGPT plan.");
    assert!(
        !app.app
            .screen()
            .enabled("role:button[Signing in...]")
            .expect("button")
    );
}

#[test]
fn success_imports_into_the_remote_machine_and_refreshes_it() {
    let mut app = App::settings("");
    app.waiting();
    app.assert_no_secret();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.assert_no_secret();
    let dump = app.dump();
    assert_eq!(dump.target[IMPORT].len(), 1);
    assert_eq!(dump.target[IMPORT][0]["instanceId"], "codex");
    assert_eq!(
        dump.target[IMPORT][0]["profile"]["credentials"]["accessToken"],
        "secret-access"
    );
    assert!(dump.primary[IMPORT].is_empty());
    app.key("ctrl+shift+f");
    app.wait("role:button[Finishing sign-in...]");
    assert!(app.dump().target[REFRESH].contains(&json!({"instanceId":"codex"})));
    app.key("ctrl+shift+l");
    app.wait("Signed in.");
    app.wait("role:button[Change account]");
    assert!(!app.shows("Finishing sign-in..."));
    app.assert_no_secret();
}

#[test]
fn a_failed_or_interrupted_sign_in_says_so_and_can_start_again() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+c");
    app.wait("ChatGPT sign-in could not finish. Try again.");
    app.waiting();
    assert!(!app.shows("ChatGPT sign-in could not finish. Try again."));
    app.key("ctrl+shift+j");
    app.wait("ChatGPT sign-in on the primary environment was interrupted. Try again.");
    app.wait("role:button[Continue with ChatGPT]");
    let dump = app.dump();
    assert!(dump.target[IMPORT].is_empty());
    assert_eq!(dump.primary[HANDOFF].len(), 2);
    assert_ne!(
        dump.primary[HANDOFF][0]["attemptId"],
        dump.primary[HANDOFF][1]["attemptId"]
    );
}

#[test]
fn cancel_ends_the_sign_in_on_this_computer() {
    let mut app = App::settings("");
    app.waiting();
    assert_eq!(app.dump().handoffs_dropped, [false]);
    app.press("role:button[Cancel]");
    app.wait("role:button[Continue with ChatGPT]");
    let dump = app.dump();
    assert_eq!(dump.handoffs_dropped, [true]);
    assert!(dump.target[IMPORT].is_empty() && dump.target[INSTALL_CANCEL].is_empty());
}

#[test]
fn cancel_during_the_runtime_install_stops_it_on_the_remote_machine() {
    let mut app = App::settings("install");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("Downloading 1.0 of 3.0 MB.");
    app.press("role:button[Cancel]");
    app.wait("role:button[Continue with ChatGPT]");
    let dump = app.dump();
    assert_eq!(
        dump.target[INSTALL_CANCEL],
        [json!({"instanceId":"codex","operationId":"install-operation"})]
    );
    assert!(dump.primary[HANDOFF].is_empty());
}

#[test]
fn retry_connection_imports_the_same_sign_in_again() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("The destination refused this connection.");
    app.assert_no_secret();
    app.press("role:button[Retry connection]");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+f");
    app.key("ctrl+shift+l");
    app.wait("Signed in.");
    let dump = app.dump();
    assert_eq!(dump.target[IMPORT].len(), 2);
    assert_eq!(dump.target[IMPORT][0], dump.target[IMPORT][1]);
    assert_eq!(
        dump.primary[HANDOFF].len(),
        1,
        "the sign-in is not repeated"
    );
}

#[test]
fn reconnecting_either_machine_during_the_sign_in_refuses_it() {
    for (chord, note) in [
        ("ctrl+shift+d", "Target reconnected"),
        ("ctrl+shift+e", "Primary reconnected"),
    ] {
        let mut app = App::settings("");
        app.waiting();
        app.key(chord);
        app.wait(note);
        app.wait(STALE);
        app.wait("role:button[Continue with ChatGPT]");
        let dump = app.dump();
        assert!(dump.target[IMPORT].is_empty(), "{note}");
        assert_eq!(dump.primary[HANDOFF].len(), 1, "{note}");
    }
}

#[test]
fn retry_after_a_reconnect_does_not_send_the_sign_in_to_the_new_session() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("role:button[Retry connection]");
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.press("role:button[Retry connection]");
    app.wait(STALE);
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().target[IMPORT].len(), 1);
}

#[test]
fn a_lost_import_reply_says_the_change_may_not_have_applied() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.wait(LOST);
    app.assert_no_secret();
    assert_eq!(app.dump().target[IMPORT].len(), 1);
}

#[test]
fn an_account_choice_made_before_a_reconnect_is_refused() {
    let mut app = App::settings("saved");
    app.press("role:button[Reconnect account]");
    app.wait("On OpenAI, sign in with the account you choose here.");
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.press("role:button[Continue with ChatGPT]");
    app.wait(STALE);
    let dump = app.dump();
    assert!(dump.target[RECONNECT_PROFILE].is_empty());
    assert!(dump.primary[HANDOFF].is_empty());
}

#[test]
fn onboarding_runs_the_handoff_for_the_machine_being_set_up() {
    let mut app = App::welcome("welcome");
    assert!(app.shows("Code with your ChatGPT subscription."));
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+a");
    app.wait("Complete sign-in in your browser.");
    app.wait("role:button[Open sign-in page]");
    let dump = app.dump();
    assert_eq!(starting_input(&dump)["environmentId"], TARGET);
    assert_eq!(dump.opened, [SIGN_IN_PAGE]);
    app.press("role:button[Cancel]");
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().handoffs_dropped, [true]);

    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("The destination refused this connection.");
    app.assert_no_secret();
    app.press("role:button[Retry connection]");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+f");
    app.assert_no_secret();
    assert_eq!(app.dump().target[IMPORT].len(), 2);
}

#[test]
fn onboarding_refuses_a_sign_in_after_the_machine_reconnects() {
    let mut app = App::welcome("welcome");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+a");
    app.wait("role:button[Open sign-in page]");
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.wait(STALE);
    app.wait("role:button[Continue with ChatGPT]");
    assert!(app.dump().target[IMPORT].is_empty());
}
