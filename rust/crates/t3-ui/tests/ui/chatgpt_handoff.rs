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
const SECOND: &str = "second-machine";
const CHANGE_ACCOUNT: &str = "chatgpt-change-account";
const PICKER: &str = "On OpenAI, sign in with the account you choose here.";
const FINISHED_INSTALL: &str = "Install already finished.";
const HANDOFF: &str = "provider.chatgpt.handoff.subscribe";
const RECONNECT_PROFILE: &str = "provider.chatgpt.reconnect-profile";
const IMPORT: &str = "provider.chatgpt.import-profile";
const INSTALL_FOLLOW: &str = "provider.install.subscribe";
const INSTALL_START: &str = "provider.install.start";
const INSTALL_CANCEL: &str = "provider.install.cancel";
const AUTH_FOLLOW: &str = "provider.auth.subscribe";
const AUTH_START: &str = "provider.auth.start";
const REFRESH: &str = "server.refreshProviders";
const UPDATE_SETTINGS: &str = "server.updateSettings";
const STALE: &str = "Connection or selection changed. Review and try again.";
const LOST: &str = "Connection lost. The change may not have applied.";
const SIGN_IN_PAGE: &str = "https://auth.openai.test/authorize";
const REFUSED: &str = "The destination refused this connection.";
const NOT_LINKED_TOAST: &str = "Could not link the ChatGPT account";
const NO_ROUTE: &str = "ChatGPT sign-in is unavailable on this remote connection.";
/// What can take the managed account row from a provider that stays selected.
const ROW_GOES: [(&str, &str); 4] = [
    ("ctrl+shift+p", "provider reset"),
    ("ctrl+shift+o", "switched to the existing CLI"),
    ("ctrl+shift+q", "sign-in capability lost"),
    ("ctrl+shift+r", "management permission lost"),
];

#[derive(Clone, Default)]
struct Dump {
    primary: BTreeMap<&'static str, Vec<Value>>,
    target: BTreeMap<&'static str, Vec<Value>>,
    second: BTreeMap<&'static str, Vec<Value>>,
    opened: Vec<String>,
    /// For each handoff subscription made, whether the client has dropped it.
    handoffs_dropped: Vec<bool>,
    auth_follows_dropped: Vec<bool>,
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

/// What a real server always advertises, before any saved profile.
fn base_methods(email: Option<&str>) -> [Value; 2] {
    [
        method("chatgpt", "Sign in with ChatGPT", email),
        method(CHANGE_ACCOUNT, "Use a different ChatGPT account", None),
    ]
}

fn provider(id: &str, name: &str, can_install: bool, auth: &str) -> Value {
    json!({
        "instanceId":id,"driver":"codex","displayName":name,"enabled":true,
        "installed":true,"version":"1.0.0","status":"warning","auth":{"status":auth},
        "checkedAt":"2026-11-21T00:00:00.000Z",
        "setup":{"canAuthenticate":true,"canInstall":can_install},
        "models":[],"slashCommands":[],"skills":[]
    })
}

fn managed_codex(server: &FakeEnvironment, providers: Vec<Value>) {
    server.edit_config(move |config| {
        let instances: serde_json::Map<String, Value> = providers
            .iter()
            .map(|provider| {
                (
                    provider["instanceId"].as_str().expect("id").to_owned(),
                    json!({"driver":"codex","enabled":true,"config":{"setupMode":"managed"}}),
                )
            })
            .collect();
        config["settings"]["providerInstances"] = Value::Object(instances);
        config["providers"] = Value::Array(providers);
    });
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
        (UPDATE_SETTINGS, TestCallKind::Unary),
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
    let second = environment(SECOND, "https://second.test", "Second remote", &spawner);
    let installing = props.scenario.contains("install");
    let saved = props.scenario.contains("saved");
    let auth = if props.scenario.contains("signed-in") {
        "authenticated"
    } else {
        "unauthenticated"
    };
    let mut providers = vec![provider("codex", "Fixture Codex", installing, auth)];
    if props.scenario.contains("two-instances") {
        providers.push(provider(
            "codex_work",
            "Work Codex",
            false,
            "unauthenticated",
        ));
    }
    managed_codex(&target, providers);
    if props.scenario.contains("unseeded") {
        target.edit_config(|config| config["settings"]["providerInstances"] = json!({}));
    }
    if props.scenario.contains("existing") {
        target.edit_config(|config| {
            config["settings"]["providerInstances"]["codex"]["config"]["setupMode"] =
                json!("existing");
        });
    }
    managed_codex(
        &second,
        vec![provider("codex", "Second Codex", false, "unauthenticated")],
    );
    if props.scenario.contains("refresh") {
        let updates = target.stream_updates("subscribeServerConfig");
        target.edit_config(|config| {
            updates
                .unbounded_send(json!({"version":1,"type":"snapshot","config":config}))
                .expect("config snapshot");
            let mut configured = config.clone();
            configured["settings"]["providerInstances"]["codex"] =
                json!({"driver":"codex","enabled":true,"config":{"setupMode":"managed"}});
            let updates = updates.clone();
            on_key("ctrl+alt+t", move |_| {
                updates
                    .unbounded_send(json!({"version":1,"type":"snapshot","config":configured}))
                    .expect("managed settings and provider status");
            });
        });
        let mut checking = provider("codex", "Fixture Codex", false, "unknown");
        checking["installed"] = json!(false);
        for (chord, providers) in [("ctrl+alt+y", json!([checking])), ("ctrl+alt+z", json!([]))] {
            let updates = updates.clone();
            on_key(chord, move |_| {
                updates
                    .unbounded_send(json!({
                        "version":1,"type":"providerStatuses","payload":{"providers":providers}
                    }))
                    .expect("provider statuses");
            });
        }
    }
    let mut methods = base_methods(saved.then_some("saved@example.com")).to_vec();
    if saved {
        methods.push(method(
            "chatgpt-profile:oaiapp_saved",
            "saved@example.com · Work",
            None,
        ));
    }
    let methods = Value::Array(methods);
    let auth_follows: Vec<_> = (0..4)
        .map(|_| {
            let updates = target.stream_updates(AUTH_FOLLOW);
            updates
                .unbounded_send(auth_state("idle", methods.clone()))
                .expect("initial auth state");
            updates
        })
        .collect();
    for server in [&target, &second] {
        for _ in 0..4 {
            server.reply(REFRESH, Ok(json!({"providers":[]})));
            server.reply(RECONNECT_PROFILE, Ok(Value::Null));
            server.reply(
                UPDATE_SETTINGS,
                Ok(
                    serde_json::to_value(t3_contracts::settings::ServerSettings::default())
                        .expect("settings"),
                ),
            );
        }
    }
    for _ in 0..4 {
        second.stream_snapshot(AUTH_FOLLOW, vec![auth_state("idle", methods.clone())]);
        second.stream_snapshot(INSTALL_FOLLOW, vec![install("idle", Some("2.0.0"))]);
    }
    let streams = Rc::new(RefCell::new(Streams {
        handoffs: (0..3).map(|_| primary.stream_updates(HANDOFF)).collect(),
        installs: Vec::new(),
        imports: (0..3).map(|_| target.defer_reply(IMPORT)).collect(),
    }));
    // Held until the test rejects it, so a cancel can fail late.
    let late_cancel = Rc::new(RefCell::new(VecDeque::new()));
    if installing {
        // The runtime row follows the install first, then each sign-in.
        streams.borrow_mut().installs = (0..4)
            .map(|_| target.stream_updates(INSTALL_FOLLOW))
            .collect();
        let installed = props.scenario.contains("two-instances");
        for (index, sender) in streams.borrow().installs.iter().enumerate() {
            // With two instances the third follow is the other one's, already installed.
            let version = (installed && index == 2).then_some("2.0.0");
            let _ = sender.unbounded_send(install("idle", version));
        }
        for _ in 0..2 {
            target.reply(INSTALL_START, Ok(install("downloading", None)));
        }
        if props.scenario.contains("late-cancel") {
            late_cancel
                .borrow_mut()
                .push_back(target.defer_reply(INSTALL_CANCEL));
        } else {
            target.reply(INSTALL_CANCEL, Ok(install("cancelled", None)));
        }
    } else {
        for _ in 0..4 {
            target.stream_snapshot(INSTALL_FOLLOW, vec![install("idle", Some("2.0.0"))]);
        }
    }

    let platform = primary
        .platform()
        .with_environment(&target)
        .with_environment(&second);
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
    let second_pairing = props
        .scenario
        .contains("two-machines")
        .then(|| second.pairing());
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
            if let Some(pairing) = second_pairing {
                connecting
                    .pair(pairing)
                    .await
                    .expect("pair the second remote");
            }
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
                    Value::Array(base_methods(None).to_vec())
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
    on_key("ctrl+shift+m", move |_| {
        if let Some(reply) = late_cancel.borrow_mut().pop_front() {
            let _ = reply.send(Err(json!({
                "_tag":"ProviderSetupError","instanceId":"codex","operation":"import",
                "detail":FINISHED_INSTALL
            })));
        }
    });
    // The target's own config or session changes under the selected provider.
    for (chord, change) in [
        ("ctrl+shift+p", "reset"),
        ("ctrl+shift+o", "existing"),
        ("ctrl+shift+q", "capability"),
        ("ctrl+shift+r", "permission"),
        ("ctrl+shift+v", "managed"),
        ("ctrl+alt+x", "disable"),
        ("ctrl+alt+w", "remove-custom"),
        ("ctrl+alt+u", "restore-custom"),
    ] {
        let (store, client) = (store.clone(), client.clone());
        on_key(chord, move |_| {
            let id = EnvironmentId(TARGET.into());
            let snapshot = store.snapshot();
            let environment = &snapshot.environments[&id];
            let mut config = environment.config.as_deref().expect("config").clone();
            let codex = t3_contracts::provider_instance::ProviderInstanceId("codex".into());
            match change {
                "reset" => {
                    config.settings.provider_instances.remove(&codex);
                    if let Some(provider) = config.providers.0.first_mut() {
                        provider.setup = None;
                    }
                }
                "existing" | "managed" => {
                    let instance = serde_json::from_value(json!({
                        "driver": "codex", "enabled": true, "config": {"setupMode": change}
                    }))
                    .expect("settings");
                    config.settings.provider_instances.insert(codex, instance);
                }
                "disable" => {
                    config
                        .settings
                        .provider_instances
                        .get_mut(&codex)
                        .expect("codex")
                        .enabled = Some(false);
                }
                "remove-custom" => {
                    config.settings.provider_instances.remove(
                        &t3_contracts::provider_instance::ProviderInstanceId("codex_work".into()),
                    );
                }
                "restore-custom" => {
                    let instance = config.settings.provider_instances[&codex].clone();
                    config.settings.provider_instances.insert(
                        t3_contracts::provider_instance::ProviderInstanceId("codex_work".into()),
                        instance,
                    );
                }
                "capability" => {
                    config.providers.0[0]
                        .setup
                        .as_mut()
                        .and_then(Option::as_mut)
                        .expect("setup")
                        .can_authenticate = false;
                }
                _ => {
                    client
                        .client(&id)
                        .and_then(|client| client.session())
                        .expect("connected target")
                        .update_grants(t3_client::permissions::SessionGrants {
                            scopes: ["orchestration:read".into(), "settings:write".into()].into(),
                            valid: true,
                        });
                    // Grants alone redraw nothing; a config frame follows them.
                    config.providers.0[0].checked_at.0 = "2026-11-22T00:00:00.000Z".into();
                }
            }
            assert!(store.set_config(&id, environment.session, config));
        });
    }
    {
        let (store, client) = (store.clone(), client.clone());
        on_key("ctrl+alt+v", move |_| {
            let id = EnvironmentId(PRIMARY.into());
            client
                .client(&id)
                .and_then(|client| client.session())
                .expect("primary session")
                .update_grants(t3_client::permissions::SessionGrants {
                    scopes: ["orchestration:read".into(), "orchestration:operate".into()].into(),
                    valid: true,
                });
            let snapshot = store.snapshot();
            let environment = &snapshot.environments[&id];
            let mut config = environment
                .config
                .as_deref()
                .expect("primary config")
                .clone();
            config.environment.label.0.push_str(" (updated)");
            assert!(store.set_config(&id, environment.session, config));
        });
    }
    // This computer reconnects, and its new socket is held until the second chord.
    let primary_back = Rc::new(RefCell::new(None));
    {
        let (primary, back) = (primary.clone(), primary_back.clone());
        let (runtime, spawn) = (client.clone(), spawner.clone());
        on_key("ctrl+shift+s", move |_| {
            back.borrow_mut().replace(primary.defer_socket());
            let runtime = runtime.clone();
            spawn(
                async move {
                    runtime
                        .reconnect(&EnvironmentId(PRIMARY.into()))
                        .await
                        .expect("reconnect");
                }
                .boxed_local(),
            );
        });
    }
    on_key("ctrl+shift+t", move |_| {
        if let Some(back) = primary_back.borrow_mut().take() {
            let _ = back.send(());
        }
    });
    let probe = props.probe;
    {
        let (primary, target, streams) = (primary.clone(), target.clone(), streams.clone());
        let second = second.clone();
        on_key("ctrl+shift+u", move |_| {
            let methods = [
                HANDOFF,
                RECONNECT_PROFILE,
                IMPORT,
                INSTALL_START,
                INSTALL_CANCEL,
                AUTH_START,
                REFRESH,
                UPDATE_SETTINGS,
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
                    second: methods.map(|m| (m, second.calls(m))).into(),
                    opened: links.opened_urls(),
                    handoffs_dropped: dropped,
                    auth_follows_dropped: auth_follows
                        .iter()
                        .take(target.calls(AUTH_FOLLOW).len())
                        .map(mpsc::UnboundedSender::is_closed)
                        .collect(),
                },
            );
        });
    }

    let left = signal(false);
    on_key("ctrl+shift+n", move |_| left.set(true));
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
                (paired.get() && !left.get()).then(|| {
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
        this.wait("role:button[/^(Continue with ChatGPT|Reconnect account|Change account)$/]");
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
fn a_dropped_machine_takes_a_sign_in_waiting_to_be_retried_with_it() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("role:button[Retry connection]");
    assert!(!app.shows(STALE));
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.wait(STALE);
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(
        app.app.screen().count("role:button[Retry connection]"),
        Ok(0)
    );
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
    app.wait("role:button[Continue with ChatGPT]");
    assert!(!app.shows(STALE), "one notice for one cause");
    assert_eq!(app.dump().target[IMPORT].len(), 1);
}

#[test]
fn an_account_choice_made_before_a_reconnect_is_refused() {
    let mut app = App::settings("saved");
    app.press("role:button[Reconnect account]");
    app.wait(PICKER);
    // This computer's connection: the remote machine's view, and the dialog, stay.
    app.key("ctrl+shift+e");
    app.wait("Primary reconnected");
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

#[test]
fn changing_the_machine_ends_the_sign_in_of_the_previous_one() {
    // Whether the provider was clicked or only shown as the first one.
    for click in [false, true] {
        let mut app = App::settings("two-machines");
        if click {
            app.press("role:button[Select Fixture Codex]");
        }
        app.press("role:button[Continue with ChatGPT]");
        app.wait("role:button[Signing in...]");
        assert_eq!(app.dump().handoffs_dropped, [false]);
        app.press("role:button[Environment scope: Remote machine]");
        app.press("role:menuitemradio[Second remote]");
        app.wait("role:button[Select Second Codex]");
        assert_eq!(app.dump().handoffs_dropped, [true], "clicked: {click}");
        // Whatever this computer still says goes nowhere.
        app.key("ctrl+shift+a");
        app.key("ctrl+shift+b");
        let dump = app.dump();
        assert!(dump.opened.is_empty(), "clicked: {click}");
        assert!(dump.target[IMPORT].is_empty(), "clicked: {click}");
        assert!(dump.second[IMPORT].is_empty(), "clicked: {click}");
        assert!(!app.shows(STALE), "nothing was replaced");
        app.press("role:button[Environment scope: Second remote]");
        app.press("role:menuitemradio[Remote machine]");
        app.wait("role:button[Continue with ChatGPT]");
    }
}

#[test]
fn choosing_another_provider_ends_the_sign_in() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().handoffs_dropped, [true]);
    app.press("role:button[Select Fixture Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().primary[HANDOFF].len(), 1);
}

#[test]
fn onboarding_ends_the_sign_in_when_its_card_goes() {
    // Signed in some other way: the card, and the sign-in with it, go.
    let mut app = App::welcome("welcome");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+a");
    app.wait("role:button[Open sign-in page]");
    assert_eq!(app.dump().handoffs_dropped, [false]);
    app.key("ctrl+shift+l");
    app.wait("role:button[Start]");
    app.key("ctrl+shift+b");
    let dump = app.dump();
    assert_eq!(dump.handoffs_dropped, [true]);
    assert!(dump.target[IMPORT].is_empty());

    // Closing the card.
    let mut app = App::welcome("welcome");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.press("role:button[Set up: Fixture Codex]");
    app.press("role:button[Set up: Fixture Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().handoffs_dropped, [true]);
}

#[test]
fn a_handed_off_row_leaves_the_sign_in_method_to_its_buttons() {
    // Real servers always advertise two methods; as TS, the row offers no menu for them.
    let mut app = App::settings("");
    assert_eq!(
        app.app.screen().count("role:combobox[Sign-in method]"),
        Ok(0)
    );
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Signing in...]");
    assert_eq!(
        app.dump().target[RECONNECT_PROFILE],
        [json!({"instanceId":"codex","methodId":"chatgpt"})]
    );
}

#[test]
fn change_account_asks_which_account_even_without_saved_ones() {
    let mut app = App::settings("signed-in");
    app.press("role:button[Change account]");
    app.wait(PICKER);
    assert!(app.shows("Use a different account"));
    assert!(app.dump().target[RECONNECT_PROFILE].is_empty());
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Signing in...]");
    assert_eq!(
        app.dump().target[RECONNECT_PROFILE],
        [json!({"instanceId":"codex","methodId":CHANGE_ACCOUNT})]
    );
}

#[test]
fn a_view_that_goes_takes_its_account_picker_with_it() {
    let mut app = App::settings("saved");
    app.press("role:button[Reconnect account]");
    app.wait(PICKER);
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.wait("role:button[Reconnect account]");
    assert!(!app.shows(PICKER));
    assert!(app.dump().primary[HANDOFF].is_empty());
}

/// Cancels an install whose cancel command is still unanswered.
fn cancel_with_a_late_reply(scenario: &str) -> App {
    let mut app = App::settings(scenario);
    app.press("role:button[Continue with ChatGPT]");
    app.wait("Downloading 1.0 of 3.0 MB.");
    app.press("role:button[Cancel]");
    app.wait("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().target[INSTALL_CANCEL].len(), 1);
    app
}

#[test]
fn a_failed_install_cancel_is_reported_on_its_card() {
    let mut app = cancel_with_a_late_reply("install late-cancel");
    app.key("ctrl+shift+m");
    app.wait(FINISHED_INSTALL);
}

#[test]
fn a_late_install_cancel_failure_leaves_a_newer_sign_in_alone() {
    // A newer sign-in of the same provider.
    let mut app = cancel_with_a_late_reply("install late-cancel");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+m");
    app.key("ctrl+shift+u");
    assert!(!app.shows(FINISHED_INSTALL));
    app.wait("role:button[Cancel]");

    // A newer sign-in of another provider.
    let mut app = cancel_with_a_late_reply("two-instances install late-cancel");
    app.press("role:button[Select Work Codex]");
    app.waiting();
    app.key("ctrl+shift+m");
    app.key("ctrl+shift+u");
    assert!(!app.shows(FINISHED_INSTALL));
    app.wait("role:button[Open sign-in page]");
    app.press("role:button[Select Fixture Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert!(!app.shows(FINISHED_INSTALL));
    assert_eq!(
        app.app.screen().count("role:button[Open sign-in page]"),
        Ok(0)
    );
}

#[test]
fn a_late_install_cancel_failure_does_not_wait_on_a_card_that_was_left() {
    let mut app = cancel_with_a_late_reply("two-instances install late-cancel");
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    app.key("ctrl+shift+m");
    app.key("ctrl+shift+u");
    app.press("role:button[Select Fixture Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert!(!app.shows(FINISHED_INSTALL));
}

#[test]
fn leaving_the_page_ends_the_sign_in() {
    let mut app = App::settings("");
    app.waiting();
    app.key("ctrl+shift+n");
    app.key("ctrl+shift+b");
    let dump = app.dump();
    assert_eq!(dump.handoffs_dropped, [true]);
    assert!(dump.target[IMPORT].is_empty());
}

#[test]
fn an_import_already_sent_runs_on_after_its_view_goes() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    app.key("ctrl+shift+f");
    app.press("role:button[Select Fixture Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    let dump = app.dump();
    assert_eq!(dump.target[IMPORT].len(), 1);
    assert!(dump.target[REFRESH].contains(&json!({"instanceId":"codex"})));
}

#[test]
fn an_old_import_reply_leaves_a_newer_sign_in_alone() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.press("role:button[Select Work Codex]");
    app.waiting();
    app.key("ctrl+shift+h");
    app.wait(NOT_LINKED_TOAST);
    app.wait("role:button[Open sign-in page]");
    app.wait("Finish signing in in your browser.");
    assert_eq!(
        app.app.screen().count("role:button[Retry connection]"),
        Ok(0)
    );
}

#[test]
fn an_import_refused_after_its_row_was_left_is_still_reported() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    assert!(!app.shows(REFUSED));
    app.key("ctrl+shift+h");
    app.wait(NOT_LINKED_TOAST);
    app.wait(REFUSED);
    app.assert_no_secret();
}

#[test]
fn a_reply_lost_after_its_row_was_left_gets_one_notice() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    app.key("ctrl+shift+d");
    app.wait("Target reconnected");
    app.wait(LOST);
    assert!(!app.shows(NOT_LINKED_TOAST), "one notice for one cause");
}

#[test]
fn leaving_a_retry_after_this_computer_reconnected_is_no_stale_session() {
    let mut app = App::settings("two-instances");
    app.waiting();
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("role:button[Retry connection]");
    app.key("ctrl+shift+e");
    app.wait("Primary reconnected");
    // This computer's part is over, so the retry is still on offer.
    app.wait("role:button[Retry connection]");
    app.press("role:button[Select Work Codex]");
    app.wait("role:button[Continue with ChatGPT]");
    let _ = app.dump();
    assert!(!app.shows(STALE));
}

/// Applies a change that takes the account row, then lets this computer finish the sign-in.
fn take_the_row(app: &mut App, chord: &str, why: &str) {
    app.key(chord);
    let dump = app.dump();
    assert_eq!(dump.handoffs_dropped, [true], "{why}");
    assert_eq!(
        app.app.screen().count("role:button[Cancel]"),
        Ok(0),
        "{why}"
    );
    app.key("ctrl+shift+a");
    app.key("ctrl+shift+b");
    let dump = app.dump();
    assert!(dump.opened.is_empty(), "{why}: {:?}", dump.opened);
    assert!(dump.target[IMPORT].is_empty(), "{why}");
    assert!(!app.shows(STALE), "{why}: nothing was replaced");
}

#[test]
fn resetting_the_provider_ends_the_sign_in() {
    let mut app = App::settings("");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Signing in...]");
    assert_eq!(app.dump().handoffs_dropped, [false]);
    app.press("role:button[Reset provider settings]");
    app.press("role:button[Confirm]");
    assert_eq!(app.dump().target[UPDATE_SETTINGS].len(), 1);
    // The server's answer: Codex is back on its defaults.
    take_the_row(&mut app, "ctrl+shift+p", "provider reset");
}

#[test]
fn a_managed_row_that_goes_takes_its_sign_in_with_it() {
    for (chord, why) in ROW_GOES {
        let mut app = App::settings("");
        app.press("role:button[Continue with ChatGPT]");
        app.wait("role:button[Signing in...]");
        assert_eq!(app.dump().handoffs_dropped, [false], "{why}");
        take_the_row(&mut app, chord, why);
    }
}

#[test]
fn a_managed_row_that_goes_takes_its_account_picker_with_it() {
    for (chord, why) in ROW_GOES {
        let mut app = App::settings("saved");
        app.press("role:button[Reconnect account]");
        app.wait(PICKER);
        app.key(chord);
        let dump = app.dump();
        assert!(!app.shows(PICKER), "{why}");
        assert!(dump.primary[HANDOFF].is_empty(), "{why}");
    }
}

#[test]
fn onboarding_ends_the_sign_in_when_this_computer_is_no_longer_a_route() {
    let mut app = App::welcome("welcome");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    app.key("ctrl+shift+b");
    app.wait("role:button[Finishing sign-in...]");
    app.key("ctrl+shift+h");
    app.wait("role:button[Retry connection]");
    app.key("ctrl+shift+s");
    app.wait(NO_ROUTE);
    let _ = app.dump();
    assert!(!app.shows(STALE), "the transfer needs only the target");
    app.key("ctrl+shift+t");
    app.wait("role:button[/^(Continue with ChatGPT|Retry connection)$/]");
    assert_eq!(
        app.app.screen().count("role:button[Retry connection]"),
        Ok(0),
        "a sign-in that lost its card is over"
    );
    assert_eq!(app.dump().target[IMPORT].len(), 1);

    // With a saved account the card offers no "Use existing CLI".
    let mut app = App::mount("welcome saved");
    app.press("role:button[Set up: Fixture Codex]");
    app.press("role:button[Reconnect account]");
    app.wait(PICKER);
    app.key("ctrl+shift+s");
    app.wait(NO_ROUTE);
    let _ = app.dump();
    assert!(!app.shows(PICKER));
    assert!(app.dump().primary[HANDOFF].is_empty());
}

#[test]
fn onboarding_ends_the_sign_in_when_its_provider_stops_being_managed() {
    // As TS, which mounts the managed setup only for a managed provider that can sign in.
    for (chord, why) in [ROW_GOES[1], ROW_GOES[2]] {
        let mut app = App::welcome("welcome");
        app.press("role:button[Continue with ChatGPT]");
        app.wait("role:button[Cancel]");
        assert_eq!(app.dump().handoffs_dropped, [false], "{why}");
        app.key(chord);
        assert_eq!(app.dump().handoffs_dropped, [true], "{why}");
        app.key("ctrl+shift+a");
        app.key("ctrl+shift+b");
        let dump = app.dump();
        assert!(dump.opened.is_empty(), "{why}: {:?}", dump.opened);
        assert!(dump.target[IMPORT].is_empty(), "{why}");
        assert!(!app.shows(STALE), "{why}: nothing was replaced");

        // With a saved account the card offers no "Use existing CLI".
        let mut app = App::mount("welcome saved");
        app.press("role:button[Set up: Fixture Codex]");
        app.press("role:button[Reconnect account]");
        app.wait(PICKER);
        app.key(chord);
        let dump = app.dump();
        assert!(!app.shows(PICKER), "{why}");
        assert!(dump.primary[HANDOFF].is_empty(), "{why}");
    }
}

#[test]
fn onboarding_keeps_a_sign_in_that_is_turning_managed_mode_on() {
    let mut app = App::welcome("welcome existing");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    let _ = app.dump();
    app.wait("role:button[Cancel]");
    assert_eq!(app.dump().target[UPDATE_SETTINGS].len(), 1);
    // The server publishes the new mode, and the sign-in goes on.
    app.key("ctrl+shift+v");
    app.wait("role:button[Cancel]");
    assert_eq!(app.dump().handoffs_dropped, [false]);
    app.key("ctrl+shift+a");
    app.wait("role:button[Open sign-in page]");
    // Switched back, it ends like any other.
    app.key("ctrl+shift+o");
    assert_eq!(app.dump().handoffs_dropped, [true]);
    // And the card can start over from the existing CLI.
    app.press("role:button[Continue with ChatGPT]");
    assert_eq!(app.dump().target[UPDATE_SETTINGS].len(), 2);
}

#[test]
fn onboarding_keeps_the_codex_card_visible_while_the_provider_is_checked() {
    let mut app = App::welcome("welcome refresh");
    app.key("ctrl+alt+y");
    app.wait("Checking Remote machine…");
    assert!(
        app.app
            .screen()
            .matches("role:button[Use existing CLI]")
            .expect("Codex card controls")
    );
    assert!(app.shows("Code with your ChatGPT subscription."));
}

#[test]
fn an_empty_provider_status_frame_keeps_the_card_until_this_computer_loses_its_route() {
    let mut app = App::welcome("welcome refresh");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    assert_eq!(app.dump().handoffs_dropped, [false]);
    app.key("ctrl+alt+z");
    assert_eq!(
        app.dump().handoffs_dropped,
        [false],
        "temporary rebuild keeps the sign-in"
    );
    assert!(
        !app.app
            .screen()
            .matches("role:button[Set up: Fixture Codex]")
            .expect("empty providers")
    );
    assert!(
        app.app
            .screen()
            .matches("role:button[Cancel]")
            .expect("retained card")
    );
    app.key("ctrl+shift+s");
    app.wait(NO_ROUTE);
    assert_eq!(
        app.dump().handoffs_dropped,
        [true],
        "a cached card cannot retain a lost route"
    );
    assert!(
        !app.app
            .screen()
            .matches("role:button[Cancel]")
            .expect("sign-in ended")
    );
}

#[test]
fn unseeded_welcome_codex_survives_an_empty_provider_status_frame() {
    let mut app = App::welcome("welcome refresh unseeded");
    app.press("role:button[Continue with ChatGPT]");
    app.wait("role:button[Cancel]");
    let dump = app.dump();
    assert_eq!(dump.target[UPDATE_SETTINGS].len(), 1);
    assert!(
        dump.primary[HANDOFF].is_empty(),
        "waiting for managed settings"
    );
    app.key("ctrl+alt+z");
    assert!(app.app.screen().matches("role:button[Cancel]").unwrap());
    app.key("ctrl+alt+t");
    assert_eq!(app.dump().handoffs_dropped, [false]);
}

#[test]
fn a_closed_welcome_card_stops_following_auth_and_does_not_reopen_during_checking() {
    let mut app = App::welcome("welcome refresh");
    assert_eq!(app.dump().auth_follows_dropped, [false]);
    app.key("ctrl+shift+l");
    app.wait("role:button[Start]");
    assert_eq!(app.dump().auth_follows_dropped, [true]);
    app.key("ctrl+alt+y");
    app.wait("Checking Remote machine…");
    assert!(
        !app.app
            .screen()
            .matches("role:button[Use existing CLI]")
            .unwrap()
    );
    assert_eq!(app.dump().auth_follows_dropped, [true]);
}

#[test]
fn a_custom_card_disappears_when_its_instance_is_removed_during_an_empty_delta() {
    let mut app = App::mount("welcome refresh two-instances");
    app.press("role:button[Set up: Work Codex]");
    app.wait("role:button[Use existing CLI]");
    app.key("ctrl+alt+z");
    assert!(
        app.app
            .screen()
            .matches("role:button[Use existing CLI]")
            .unwrap()
    );
    app.key("ctrl+alt+w");
    assert!(
        !app.app
            .screen()
            .matches("role:button[Use existing CLI]")
            .unwrap()
    );
    // A settings-only update must not restore the deleted instance's old status.
    app.key("ctrl+alt+u");
    assert!(
        !app.app
            .screen()
            .matches("role:button[Use existing CLI]")
            .unwrap()
    );
}

#[test]
fn an_empty_provider_delta_still_ends_handoffs_and_pickers_when_access_changes() {
    for (chord, ending) in [
        ("ctrl+shift+s", "primary disconnected"),
        ("ctrl+alt+v", "primary lost providers:manage"),
        ("ctrl+shift+o", "switched to the existing CLI"),
        ("ctrl+shift+p", "reset the provider"),
        ("ctrl+alt+x", "disabled the provider"),
    ] {
        let mut app = App::welcome("welcome refresh");
        app.press("role:button[Continue with ChatGPT]");
        app.wait("role:button[Cancel]");
        app.key("ctrl+alt+z");
        assert_eq!(app.dump().handoffs_dropped, [false], "{ending}");
        app.key(chord);
        assert_eq!(app.dump().handoffs_dropped, [true], "{ending}");
        assert!(
            !app.app.screen().matches("role:button[Cancel]").unwrap(),
            "{ending}"
        );
        app.key("ctrl+shift+a");
        app.key("ctrl+shift+b");
        let dump = app.dump();
        assert!(dump.target[IMPORT].is_empty(), "{ending}");
        assert!(dump.opened.is_empty(), "{ending}");

        let mut app = App::mount("welcome refresh saved");
        app.press("role:button[Set up: Fixture Codex]");
        app.press("role:button[Reconnect account]");
        app.wait(PICKER);
        app.key("ctrl+alt+z");
        assert!(app.shows(PICKER), "{ending}");
        app.key(chord);
        let dump = app.dump();
        assert!(!app.shows(PICKER), "{ending}");
        assert!(dump.primary[HANDOFF].is_empty(), "{ending}");
        assert!(dump.target[IMPORT].is_empty(), "{ending}");
    }
}
