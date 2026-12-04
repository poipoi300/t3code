//! Providers settings through the settings route, with a paired client and a wire fixture.

#[path = "chatgpt_handoff.rs"]
mod chatgpt_handoff;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
};

use futures::{
    FutureExt, StreamExt,
    channel::mpsc,
    future::{Either, LocalBoxFuture, select},
    stream::LocalBoxStream,
};
use nsh_core::{Checked, prelude::*};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    platform::{
        HostAction, HostFuture, HostReply, HttpRequest, HttpResponse, Platform, PlatformError,
        PlatformEvent, SocketRequest, Storage, StorageArea, StorageKey, StorageTransaction,
        StorageWrite, WebSocket,
    },
    services::providers::{TestCallKind, TestFrame},
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
    types::EnvironmentId,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

type WireLog = BTreeMap<&'static str, Vec<serde_json::Value>>;

static WIRE_LOGS: Mutex<BTreeMap<u32, WireLog>> = Mutex::new(BTreeMap::new());

struct Probe(u32);

impl Probe {
    fn new() -> Self {
        static NEXT_ID: AtomicU32 = AtomicU32::new(0);
        Self(NEXT_ID.fetch_add(1, Ordering::Relaxed))
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        WIRE_LOGS.lock().expect("wire logs").remove(&self.0);
    }
}

#[derive(Clone, PartialEq, Props)]
struct ProvidersFixture {
    two_environments: bool,
    probe: u32,
    scenario: String,
}

#[component]
fn Providers(props: ProvidersFixture) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Settings(SettingsPage::Providers)));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let managed_scenario = props.scenario.starts_with("managed");
    let server = if managed_scenario {
        FakeEnvironment::at_origin("provider-machine", "http://localhost:3499", spawner.clone())
    } else {
        FakeEnvironment::new("provider-machine", spawner.clone())
    };
    if props.scenario == "read-only" {
        server.set_permissions(&["orchestration:read", "settings:write"]);
    } else {
        server.set_permissions(&[
            "orchestration:read",
            "orchestration:operate",
            "providers:manage",
            "settings:write",
            "terminal:read",
            "terminal:operate",
        ]);
    }
    server.edit_config(|config| {
        config["environment"]["platform"]["os"] = json!("linux");
        config["providers"] = json!([{
            "instanceId": "codex",
            "driver": "codex",
            "displayName": "Fixture Codex",
            "enabled": true,
            "installed": true,
            "version": "1.0.0",
            "status": "ready",
            "auth": {"status": "authenticated"},
            "checkedAt": "2026-11-21T00:00:00.000Z",
            "setup": {"canAuthenticate": true, "canInstall": false},
            "models": [{"slug": "fixture-model", "name": "Fixture Model", "capabilities": null, "isCustom": false}],
            "slashCommands": [],
            "skills": []
        }, {
            "instanceId": "claudeAgent",
            "driver": "claudeAgent",
            "displayName": "Fixture Claude",
            "enabled": true,
            "installed": false,
            "version": null,
            "status": "warning",
            "auth": {"status": "unknown"},
            "checkedAt": "2026-11-21T00:00:00.000Z",
            "models": [],
            "slashCommands": [],
            "skills": []
        }]);
        config["settings"]["providerInstances"]["codex"] = json!({
            "driver": "codex", "enabled": true, "displayName": "Fixture Codex"
        });
        if props.scenario == "model-prefs" {
            config["providers"][0]["models"] = json!([
                {"slug":"fixture-model","name":"Fixture Model","capabilities":null,"isCustom":false},
                {"slug":"other-model","name":"Other Model","capabilities":null,"isCustom":false}
            ]);
        }
        if props.scenario == "policy" {
            config["settings"]["providerInstances"]["codex"]["enabled"] = json!(false);
            config["managedPolicy"] = json!({
                "organization":"Fixture policy","lockedSettings":[],
                "limits":{"providers":{"allowedDrivers":["claudeAgent"],"lockedInstanceFields":{"codex":["displayName"]}}}
            });
        }
        if props.scenario == "secret-sources" {
            config["secretReferences"] = json!(true);
            config["settings"]["secretProviders"] = json!({
                "vault": {"kind":"one_password","label":"Personal vault","config":{"account":"my.1password.com"}}
            });
        }
        if props.scenario == "project-overrides" {
            config["environment"]["capabilities"]["projectProviderInstanceOverrides"] = json!(true);
            config["settings"]["projectSettingsOverrides"]["project"] =
                json!({"providerInstances":{"codex":{"enabled":false}}});
        }
        if props.scenario == "acp" {
            config["providers"][0]["instanceId"] = json!("registry-fixture");
            config["providers"][0]["driver"] = json!("acpRegistry");
            config["providers"][0]["displayName"] = json!("Registry Fixture");
            config["providers"][0]["nativeSessions"] = json!({"canList":true,"canLoad":true,"canResume":false,"canDelete":true});
            config["settings"]["providerInstances"] = json!({
                "registry-fixture":{"driver":"acpRegistry","enabled":true,"config":{"agentId":"registry-agent","source":"managed"}}
            });
        }
        if !props.scenario.is_empty() {
            config["providers"][0]["auth"]["status"] = json!("unknown");
        }
        if managed_scenario || props.scenario == "remote-managed" {
            config["settings"]["providerInstances"]["codex"]["config"] = json!({"setupMode":"managed"});
        }
        if props.scenario == "install" || managed_scenario {
            config["providers"][0]["setup"]["canInstall"] = json!(true);
            if props.scenario == "install" {
                config["settings"]["providerInstances"]["codex"]["enabled"] = json!(false);
            }
        }
    });
    let saved = serde_json::to_value(t3_contracts::settings::ServerSettings::default())
        .expect("settings reply");
    if matches!(
        props.scenario.as_str(),
        "terminal-refused"
            | "terminal-deferred"
            | "terminal-done"
            | "terminal-cancelling"
            | "terminal-cancel-refused-held"
    ) {
        // The first send's reply is held until ctrl+shift+e: refused, still waiting, or with
        // the sign-in finished (which closes the terminal).
        let reply = stored(Some(server.defer_reply("provider.auth.respond")));
        let scenario = props.scenario.clone();
        on_key("ctrl+shift+e", move |_| {
            if let Some(reply) = reply.replace(None) {
                let _ = reply.send(match scenario.as_str() {
                    "terminal-deferred" | "terminal-cancelling" | "terminal-cancel-refused-held" => Ok(auth(
                        "waiting",
                        json!({"type":"terminal","id":"auth-interaction","output":"Private prompt"}),
                    )),
                    "terminal-done" => Ok(auth("succeeded", Value::Null)),
                    _ => Err(json!({
                        "_tag":"ProviderSetupError","instanceId":"codex","operation":"respond",
                        "detail":"The sign-in program exited."
                    })),
                });
            }
        });
    }
    let deferred = match props.scenario.as_str() {
        "hub-disconnect" => Some("server.updateSettings"),
        "callback-lost" => Some("provider.auth.complete"),
        "managed-direct-lost" => Some("provider.auth.start"),
        _ => None,
    };
    if props.scenario == "terminal-cancelling" {
        // Cancel reaches the server, which has yet to answer.
        let _held = stored(Some(server.defer_reply("provider.auth.cancel")));
    }
    if let Some(answer) = props.scenario.strip_prefix("terminal-cancel-") {
        // Cancel's reply is held until ctrl+shift+k: refused, lost, or answered with a state
        // that still shows the terminal (the update that closes it has yet to come).
        let held = stored(Some(server.defer_reply("provider.auth.cancel")));
        let (host, answer) = (server.clone(), answer.to_owned());
        on_key("ctrl+shift+k", move |_| {
            let Some(reply) = held.replace(None) else {
                return;
            };
            match answer.as_str() {
                "refused" | "refused-held" => {
                    let _ = reply.send(Err(json!({
                        "_tag":"ProviderSetupError","instanceId":"codex","operation":"cancel",
                        "detail":"Temporary cancel glitch"
                    })));
                }
                "kept" => {
                    let _ = reply.send(Ok(auth(
                        "waiting",
                        json!({"type":"terminal","id":"auth-interaction","output":"Private prompt"}),
                    )));
                }
                // The socket drops after Cancel was sent: whether it applied is unknown.
                _ => {
                    host.disconnect_sockets();
                    held.replace(Some(reply));
                }
            }
        });
    }
    if props.scenario == "managed-saved-deferred" {
        let _held = stored(Some(server.defer_reply("provider.auth.removeMethod")));
    }
    if let Some(method) = deferred {
        // The write reaches the server, which never answers before the socket drops.
        let reply = stored(server.defer_reply(method));
        let host = server.clone();
        on_key("ctrl+shift+d", move |_| {
            assert_eq!(host.calls(method).len(), 1);
            host.disconnect_sockets();
            reply.with(|_| ());
        });
    }
    for _ in 0..4 {
        server.reply("server.updateSettings", Ok(saved.clone()));
    }
    server.register(
        "server.uninstallAcpRegistryManagedBinary",
        TestCallKind::Unary,
    );
    server.reply(
        "server.uninstallAcpRegistryManagedBinary",
        Ok(json!({"agentId":"registry-agent","removed":true})),
    );
    server.register("server.refreshProviders", TestCallKind::Unary);
    server.reply(
        "server.refreshProviders",
        Err(json!({"_tag":"ServerProviderUpdateError","detail":"Fixture refresh failed"})),
    );
    if props.scenario == "acp" {
        for (method, result) in [
            (
                "server.listAcpRegistrySessions",
                json!({
                    "sessions":[{
                        "sessionId":"native-session","cwd":"/workspace/project","additionalDirectories":[],
                        "title":"Native fixture","updatedAt":null,"importedThreadId":null
                    }],
                    "nextCursor":null,"canLoad":true,"canResume":false,"canDelete":true
                }),
            ),
            (
                "server.importAcpRegistrySession",
                json!({"threadId":"imported-thread","imported":true}),
            ),
            ("server.deleteAcpRegistrySession", json!({"deleted":true})),
        ] {
            server.register(method, TestCallKind::Unary);
            server.reply(method, Ok(result.clone()));
            server.reply(method, Ok(result));
        }
    }
    let second = props.two_environments.then(|| {
        FakeEnvironment::at_origin(
            "second-provider-machine",
            "https://second.test",
            spawner.clone(),
        )
    });
    let mut platform = server.platform();
    if let Some(second) = &second {
        second.edit_config(|config| config["environment"]["label"] = json!("Second machine"));
        platform = platform.with_environment(second);
    }
    let script_log = Rc::new(RefCell::new(WireLog::new()));
    let mut streams = BTreeMap::new();
    let initial = match props.scenario.as_str() {
        "terminal"
        | "terminal-refused"
        | "terminal-deferred"
        | "terminal-done"
        | "terminal-cancelling"
        | "terminal-cancel-refused"
        | "terminal-cancel-refused-held"
        | "terminal-cancel-kept"
        | "terminal-cancel-lost" => auth(
            "waiting",
            json!({"type":"terminal","id":"auth-interaction","output":"Private prompt"}),
        ),
        "draft-credentials" => auth(
            "waiting",
            json!({
                "type":"credentials","id":"auth-interaction",
                "fields":[{"name":"apiKey","label":"API key","secret":true}]
            }),
        ),
        "fallback" => {
            let mut waiting = auth("waiting", Value::Null);
            waiting["authorizationUrl"] = json!("https://signin.test/fallback");
            waiting
        }
        "callback" | "callback-refused" | "callback-lost" | "managed-waiting" => auth(
            "waiting",
            json!({
                "type":"browser","id":"auth-interaction","url":"https://signin.test/callback",
                "requiresConsent":false,"acceptsCallback":true
            }),
        ),
        "managed-saved" => {
            let mut idle = auth("idle", Value::Null);
            idle["methods"] = json!([
                {"id":"chatgpt","name":"Sign in with ChatGPT","description":null,"type":"agent"},
                {"id":"chatgpt-profile:work","name":"work@example.com","description":null,"type":"agent","canRemove":true},
                {"id":"chatgpt-change-account","name":"Use a different ChatGPT account","description":null,"type":"agent"}
            ]);
            idle
        }
        "managed-saved-two" | "managed-saved-deferred" => {
            let mut idle = auth("idle", Value::Null);
            idle["methods"] = json!([
                {"id":"chatgpt","name":"Sign in with ChatGPT","description":null,"type":"agent"},
                {"id":"chatgpt-profile:work","name":"work@example.com","description":null,"type":"agent","canRemove":true},
                {"id":"chatgpt-profile:home","name":"home@example.com","description":null,"type":"agent","canRemove":true},
                {"id":"chatgpt-change-account","name":"Use a different ChatGPT account","description":null,"type":"agent"}
            ]);
            idle
        }
        "signed-in" => auth("succeeded", Value::Null),
        "invalid-url" => auth(
            "waiting",
            json!({
                "type":"browser","id":"auth-interaction","url":"https://[invalid","requiresConsent":true
            }),
        ),
        "managed" | "managed-direct-lost" => {
            let mut idle = auth("idle", Value::Null);
            idle["methods"] = json!([
                {"id":"chatgpt","name":"Sign in with ChatGPT","description":null,"type":"agent"},
                {"id":"chatgpt-change-account","name":"Use a different ChatGPT account","description":null,"type":"agent"}
            ]);
            idle
        }
        _ => auth("idle", Value::Null),
    };
    streams.insert("provider.auth.subscribe", initial);
    if props.scenario == "install" || managed_scenario {
        let mut runtime = install("idle");
        if managed_scenario {
            runtime["installedVersion"] = runtime["version"].clone();
        }
        streams.insert("provider.install.subscribe", runtime);
    }
    for (method, response) in [
        (
            "provider.auth.start",
            Ok(auth(
                "waiting",
                json!({"type":"browser","id":"auth-interaction","url":"https://signin.test/consent","requiresConsent":true}),
            )),
        ),
        ("provider.auth.cancel", Ok(auth("cancelled", Value::Null))),
        ("provider.auth.logout", Ok(auth("idle", Value::Null))),
        (
            "provider.auth.respond",
            if props.scenario == "consent-denied" {
                Err(
                    json!({"_tag":"ProviderSetupError","instanceId":"codex","operation":"respond","detail":"Consent refused"}),
                )
            } else if matches!(
                props.scenario.as_str(),
                "terminal"
                    | "terminal-deferred"
                    | "terminal-done"
                    | "terminal-cancelling"
                    | "terminal-cancel-refused"
                    | "terminal-cancel-refused-held"
                    | "terminal-cancel-kept"
                    | "terminal-cancel-lost"
            ) {
                // The sign-in program turns echo off: what is typed never comes back.
                Ok(auth(
                    "waiting",
                    json!({"type":"terminal","id":"auth-interaction","output":"Private prompt"}),
                ))
            } else {
                Ok(auth("waiting", Value::Null))
            },
        ),
        (
            "provider.auth.complete",
            if props.scenario == "callback-refused" {
                Err(json!({
                    "_tag":"ProviderSetupError","instanceId":"codex","operation":"complete",
                    "detail":"This redirect URL does not belong to the active ChatGPT sign-in."
                }))
            } else {
                Ok(auth("verifying", Value::Null))
            },
        ),
        ("provider.auth.removeMethod", Ok(auth("idle", Value::Null))),
        ("provider.install.start", Ok(install("downloading"))),
        ("provider.install.cancel", Ok(install("cancelled"))),
        ("provider.install.remove", Ok(install("succeeded"))),
    ] {
        server.register(method, TestCallKind::Unary);
        if method == "provider.auth.respond"
            && matches!(
                props.scenario.as_str(),
                "terminal"
                    | "terminal-deferred"
                    | "terminal-done"
                    | "terminal-cancelling"
                    | "terminal-cancel-refused"
                    | "terminal-cancel-refused-held"
                    | "terminal-cancel-kept"
                    | "terminal-cancel-lost"
            )
        {
            for _ in 0..64 {
                server.reply(method, response.clone());
            }
        }
        if method == "provider.auth.removeMethod" && props.scenario == "managed-saved-two" {
            let mut after_first = auth("idle", Value::Null);
            after_first["methods"] = json!([
                {"id":"chatgpt","name":"Sign in with ChatGPT","description":null,"type":"agent"},
                {"id":"chatgpt-profile:home","name":"home@example.com","description":null,"type":"agent","canRemove":true},
                {"id":"chatgpt-change-account","name":"Use a different ChatGPT account","description":null,"type":"agent"}
            ]);
            server.reply(method, Ok(after_first));
        }
        if !(method == "provider.auth.removeMethod" && props.scenario == "managed-saved-deferred")
            && !(method == "provider.auth.cancel"
                && (props.scenario == "terminal-cancelling"
                    || props.scenario.starts_with("terminal-cancel-")))
            && !(method == "provider.auth.start" && props.scenario == "managed-direct-lost")
        {
            server.reply(method, response);
        }
    }
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        ScriptPlatform {
            base: platform,
            probe: props.probe,
            streams: Rc::new(streams),
            log: script_log.clone(),
        },
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    provide_context(Rt::new(
        store.clone(),
        Rc::new(client.clone()),
        Choice::Client,
    ));
    provide_context(t3_ui::runtime::services::links::link_opener(&client));
    let rename_provider = props.scenario == "draft-credentials";
    on_key("ctrl+shift+g", move |_| {
        let id = EnvironmentId("provider-machine".into());
        let snapshot = store.snapshot();
        let environment = &snapshot.environments[&id];
        let mut config = environment
            .config
            .as_ref()
            .expect("server config")
            .as_ref()
            .clone();
        config.providers.0[0].checked_at =
            serde_json::from_value(json!("2026-11-21T01:00:00.000Z")).expect("fixture timestamp");
        if rename_provider {
            config
                .settings
                .provider_instances
                .get_mut(&t3_contracts::provider_instance::ProviderInstanceId(
                    "codex".into(),
                ))
                .expect("fixture Codex configuration")
                .display_name = Some(Some("Renamed Codex".into()));
        }
        assert!(store.set_config(&id, environment.session, config));
    });
    let reconnected = signal(false);
    {
        let runtime = client.clone();
        let spawn = spawner.clone();
        on_key("ctrl+shift+r", move |_| {
            let runtime = runtime.clone();
            spawn(
                async move {
                    let id = EnvironmentId("provider-machine".into());
                    let mut changes = runtime.store().subscribe_environment(&id);
                    let prior = runtime.store().snapshot().environments[&id].session;
                    runtime.reconnect(&id).await.expect("reconnect");
                    while changes.next().await.is_some() {
                        let snapshot = runtime.store().snapshot();
                        if snapshot.environments[&id].session != prior
                            && runtime
                                .client(&id)
                                .and_then(|client| client.session())
                                .is_some()
                        {
                            reconnected.set(true);
                            break;
                        }
                    }
                }
                .boxed_local(),
            );
        });
    }
    let pairing = client.pair(server.pairing());
    let connecting = client.clone();
    let legacy = props.scenario == "model-prefs";
    spawner(
        async move {
            if legacy {
                connecting.settings().update_client(serde_json::from_value(json!({
                    "favorites":[{"provider":"codex","model":"legacy-favorite"}],
                    "providerModelPreferences":{"codex":{"hiddenModels":["legacy-hidden"],"modelOrder":["other-model","fixture-model"]}}
                })).expect("legacy model preference patch")).await.expect("save fixture preferences");
            }
            pairing.await.expect("pair the fixture");
            if let Some(second) = second {
                connecting
                    .pair(second.pairing())
                    .await
                    .expect("pair the second fixture");
            }
        }
        .boxed_local(),
    );
    let probe = props.probe;
    on_key("ctrl+shift+u", move |_| {
        let mut log = script_log.borrow().clone();
        log.extend(
            [
                "server.updateSettings",
                "terminal.open",
                "terminal.write",
                "provider.auth.start",
                "provider.auth.respond",
                "provider.auth.cancel",
                "provider.auth.logout",
                "provider.auth.complete",
                "provider.auth.removeMethod",
                "provider.install.start",
                "provider.install.cancel",
                "provider.install.remove",
                "server.listAcpRegistrySessions",
                "server.importAcpRegistrySession",
                "server.deleteAcpRegistrySession",
                "server.uninstallAcpRegistryManagedBinary",
                "server.refreshProviders",
            ]
            .into_iter()
            .map(|method| (method, server.calls(method))),
        );
        WIRE_LOGS.lock().expect("wire logs").insert(probe, log);
    });
    t3_ui::ui::toast::toast_provider(
        view()
            .flex_1()
            .child(untracked(|| {
                shell::screen_for(SettingsPage::Providers, &client)
            }))
            .child(text(move || {
                if reconnected.get() {
                    "Provider environment reconnected"
                } else {
                    ""
                }
            }))
            .child(t3_ui::ui::confirm::confirm_dialog_host()),
        t3_ui::ui::toast::Position::TopRight,
    )
}

fn start(width: f32, idiom: nsh_core::platform::Idiom) -> (Headless, Probe) {
    start_scenario(width, idiom, "")
}

fn start_scenario(
    width: f32,
    idiom: nsh_core::platform::Idiom,
    scenario: &str,
) -> (Headless, Probe) {
    let probe = Probe::new();
    let root_probe = probe.0;
    let scenario = scenario.to_owned();
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(width), px(1400.0)),
        ..EngineConfig::new(Root::new::<Providers>(move || ProvidersFixture {
            two_environments: !scenario.starts_with("managed"),
            probe: root_probe,
            scenario: scenario.clone(),
        }))
    };
    config.environment.idiom = idiom;
    (Headless::start(config).expect("providers harness"), probe)
}

fn desktop() -> (Headless, Probe) {
    start(1280.0, nsh_core::platform::Idiom::Desktop)
}

fn phone() -> (Headless, Probe) {
    start(390.0, nsh_core::platform::Idiom::Phone)
}

fn calls_opt(app: &mut Headless, probe: &Probe, method: &str) -> Vec<serde_json::Value> {
    app.press_key("ctrl+shift+u")
        .expect("read fixture requests");
    WIRE_LOGS
        .lock()
        .expect("wire logs")
        .get(&probe.0)
        .and_then(|log| log.get(method))
        .cloned()
        .unwrap_or_default()
}

fn calls(app: &mut Headless, probe: &Probe, method: &str) -> Vec<serde_json::Value> {
    let captured = calls_opt(app, probe, method);
    if !WIRE_LOGS
        .lock()
        .expect("wire logs")
        .get(&probe.0)
        .is_some_and(|log| log.contains_key(method))
    {
        panic!("missing fixture log for {method}");
    }
    captured
}

fn list_and_default((mut app, probe): (Headless, Probe)) {
    app.wait_for("role:button[Select Fixture Codex]")
        .expect("live provider list");
    app.wait_for("Authenticated").expect("provider status");
    app.press("role:combobox[Default model]")
        .expect("open default model");
    app.press("role:option[Fixture Model]")
        .expect("select advertised model");
    app.settle();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(
        updates[0]["patch"]["defaultModelSelection"],
        json!({"instanceId":"codex","model":"fixture-model"})
    );
    app.press("role:switch[Enable Fixture Codex]")
        .expect("disable provider");
    app.settle();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 2, "{updates:?}");
    assert_eq!(
        updates[1]["providerInstanceMutation"],
        json!({
            "operation":"upsert", "instanceId":"codex",
            "instance":{"driver":"codex", "displayName":"Fixture Codex", "enabled":false}
        })
    );
}

fn account((mut app, probe): (Headless, Probe)) {
    app.wait_for("role:button[Select Fixture Codex]")
        .expect("live provider list");
    app.wait_for("Setup").expect("provider setup section");
    app.wait_for("Sign out")
        .expect("authenticated provider account");
    app.press("role:button[Select Fixture Claude]")
        .expect("select the uninstalled provider");
    app.press("role:button[Install]")
        .expect("open the install terminal");
    app.wait_for("Review the command, then press Enter to run it.")
        .expect("command prefilled");
    let writes = calls(&mut app, &probe, "terminal.write");
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(
        writes[0]["data"],
        "curl -fsSL https://claude.ai/install.sh | bash"
    );
    let opens = calls(&mut app, &probe, "terminal.open");
    assert_eq!(opens.len(), 1, "{opens:?}");
    assert_eq!(opens[0]["providerInstanceId"], "claudeAgent");
}

fn models_and_usage((mut app, probe): (Headless, Probe)) {
    app.wait_for("role:button[Select Fixture Codex]")
        .expect("live provider list");
    app.wait_for("Models").expect("provider models section");
    app.wait_for("Fixture Model").expect("advertised model");
    app.wait_for("Usage providers")
        .expect("environment usage sources");
    app.wait_for("Load balancing")
        .expect("two connected machines");
    app.press("role:button[Add Fixture Model to favorites]")
        .expect("favorite the model");
    app.settle();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 1, "{updates:?}");
    assert_eq!(
        updates[0]["patch"]["setModelFavorites"],
        json!([
            {"provider":"codex","model":"fixture-model","favorite":true}
        ])
    );
    app.press("role:button[Add hub]").expect("open hub setup");
    app.type_text("label:Hub URL", "https://fixture-hub.test:8318")
        .expect("enter hub URL");
    app.type_text("label:Management key", "fixture-key")
        .expect("enter a fixture key");
    app.press("role:dialog[Add a CLIProxyAPI hub] >> role:button[Add hub]")
        .expect("save the hub");
    app.settle();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 2, "{updates:?}");
    assert_eq!(
        updates[1]["patch"]["usageLimitSources"]["cliproxy-fixture-hub.test-8318"],
        json!({
            "kind":"cliproxy", "url":"https://fixture-hub.test:8318", "managementKey":"fixture-key", "enabled":true
        })
    );
    let toggle = "role:switch[Automatically balance load]";
    let before = app
        .screen()
        .accessibility_state(toggle)
        .expect("balancing switch")
        .checked;
    app.press(toggle)
        .expect("change the device balancing preference");
    app.wait_until(
        "the saved balancing preference is reflected by the switch",
        nsh_testing::WAIT,
        |screen| {
            screen
                .accessibility_state(toggle)
                .is_ok_and(|state| state.checked.is_some() && state.checked != before)
        },
    )
    .expect("balancing preference persisted");
}

#[test]
fn desktop_provider_list_and_default() {
    list_and_default(desktop());
}
#[test]
fn phone_provider_list_and_default() {
    list_and_default(phone());
}
#[test]
fn desktop_provider_account() {
    account(desktop());
}
#[test]
fn phone_provider_account() {
    account(phone());
}
#[test]
fn desktop_provider_models_and_usage() {
    models_and_usage(desktop());
}
#[test]
fn phone_provider_models_and_usage() {
    models_and_usage(phone());
}

fn auth(phase: &str, interaction: Value) -> Value {
    json!({
        "instanceId":"codex", "phase":phase,
        "flowId": (phase == "waiting").then_some("auth-flow"),
        "authorizationUrl":null, "expiresAt":null, "message":null,
        "interaction":interaction
    })
}

fn install(phase: &str) -> Value {
    json!({
        "driver":"codex", "phase":phase, "operationId": (phase == "downloading").then_some("install-operation"),
        "downloadedBytes":1000000, "totalBytes":3000000,
        "version":"2.0.0", "installedVersion":"1.0.0", "canRemove":true, "message":null
    })
}

#[derive(Clone)]
struct ScriptPlatform {
    base: EnvironmentPlatform,
    probe: u32,
    streams: Rc<BTreeMap<&'static str, Value>>,
    log: Rc<RefCell<WireLog>>,
}

impl Storage for ScriptPlatform {
    fn get(&self, area: StorageArea, key: StorageKey) -> HostFuture<'_, Option<Vec<u8>>> {
        self.base.get(area, key)
    }
    fn write(&self, area: StorageArea, writes: Vec<StorageWrite>) -> HostFuture<'_, ()> {
        self.record_storage(&writes);
        self.base.write(area, writes)
    }
    fn list(&self, area: StorageArea, namespace: String) -> HostFuture<'_, Vec<StorageKey>> {
        self.base.list(area, namespace)
    }
    fn transaction(&self, transaction: StorageTransaction) -> HostFuture<'_, bool> {
        self.record_storage(&transaction.ordinary);
        self.base.transaction(transaction)
    }
}

impl ScriptPlatform {
    fn record_storage(&self, writes: &[StorageWrite]) {
        for write in writes {
            let mut log = self.log.borrow_mut();
            if let Some(value) = write.value.as_deref() {
                log.entry("storage_writes")
                    .or_default()
                    .push(json!(String::from_utf8_lossy(value).into_owned()));
                if let Ok(settings) = serde_json::from_slice::<Value>(value)
                    && let Some(weights) = settings
                        .get("payload")
                        .and_then(|payload| payload.get("loadBalancingWeights"))
                {
                    log.entry("loadBalancingWeights")
                        .or_default()
                        .push(weights.clone());
                }
            }
        }
    }
}

impl Platform for ScriptPlatform {
    fn now_epoch_ms(&self) -> u64 {
        self.base.now_epoch_ms()
    }
    fn monotonic_ms(&self) -> u64 {
        self.base.monotonic_ms()
    }
    fn random_bytes(&self, length: usize) -> Result<Vec<u8>, PlatformError> {
        self.base.random_bytes(length)
    }
    fn sleep(&self, milliseconds: u64) -> LocalBoxFuture<'_, ()> {
        self.base.sleep(milliseconds)
    }
    fn yield_to_host(&self) -> LocalBoxFuture<'_, ()> {
        self.base.yield_to_host()
    }
    fn events(&self) -> LocalBoxStream<'static, PlatformEvent> {
        self.base.events()
    }
    fn http(&self, request: HttpRequest) -> HostFuture<'_, HttpResponse> {
        self.base.http(request)
    }
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        if let HostAction::OpenUrl(url) = action {
            self.log
                .borrow_mut()
                .entry("OpenUrl")
                .or_default()
                .push(json!(url));
            WIRE_LOGS
                .lock()
                .expect("wire logs")
                .entry(self.probe)
                .or_default()
                .insert("OpenUrl", self.log.borrow()["OpenUrl"].clone());
            return async { Ok(HostReply::Unit) }.boxed_local();
        }
        self.base.host(action)
    }
    fn websocket(&self, request: SocketRequest) -> HostFuture<'_, Box<dyn WebSocket>> {
        async move {
            let (send, events) = mpsc::unbounded();
            Ok(Box::new(ScriptSocket {
                base: self.base.websocket(request).await?,
                streams: self.streams.clone(),
                log: self.log.clone(),
                send,
                events,
                subscriptions: BTreeSet::new(),
            }) as Box<dyn WebSocket>)
        }
        .boxed_local()
    }
}

struct ScriptSocket {
    base: Box<dyn WebSocket>,
    streams: Rc<BTreeMap<&'static str, Value>>,
    log: Rc<RefCell<WireLog>>,
    send: mpsc::UnboundedSender<TestFrame>,
    events: mpsc::UnboundedReceiver<TestFrame>,
    subscriptions: BTreeSet<String>,
}

impl WebSocket for ScriptSocket {
    fn send(&mut self, frame: TestFrame) -> HostFuture<'_, ()> {
        let text = match &frame {
            TestFrame::Text(text) => Some(text.as_str()),
            TestFrame::Binary(bytes) => std::str::from_utf8(bytes).ok(),
        };
        if let Some(request) = text.and_then(|text| serde_json::from_str::<Value>(text).ok()) {
            match request["_tag"].as_str() {
                Some("Request") => {
                    if !request["id"].is_null()
                        && let Some(tag) = request["tag"].as_str()
                        && let Some((tag, state)) = self.streams.get_key_value(tag)
                    {
                        self.log
                            .borrow_mut()
                            .entry(tag)
                            .or_default()
                            .push(request["payload"].clone());
                        let id = &request["id"];
                        self.subscriptions.insert(id.to_string());
                        self.send
                            .unbounded_send(TestFrame::Text(
                                json!({
                                    "_tag":"Chunk", "requestId":id, "values":[state]
                                })
                                .to_string(),
                            ))
                            .expect("stream is open");
                        return async { Ok(()) }.boxed_local();
                    }
                }
                Some("Ack" | "Interrupt")
                    if self
                        .subscriptions
                        .contains(&request["requestId"].to_string()) =>
                {
                    return async { Ok(()) }.boxed_local();
                }
                _ => {}
            }
        }
        self.base.send(frame)
    }

    fn receive(&mut self) -> HostFuture<'_, Option<TestFrame>> {
        async move {
            match select(self.events.next(), self.base.receive()).await {
                Either::Left((frame, _)) => Ok(frame),
                Either::Right((frame, _)) => frame,
            }
        }
        .boxed_local()
    }

    fn close(&mut self) -> HostFuture<'_, ()> {
        self.base.close()
    }
}

/// Records whether each mounted input is masked (`InputConfig::secure`), as it mounts.
fn observe_secure(
    app: &mut Headless,
) -> std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<nsh_core::NodeId, bool>>> {
    let secure = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let observed = secure.clone();
    app.observe(move |_, batch| {
        for item in &batch.items {
            if let nsh_core::MountItem::Input { id, config } = item {
                observed
                    .lock()
                    .expect("input configs")
                    .insert(*id, config.secure);
            }
        }
    });
    secure
}

fn assert_masked(
    app: &Headless,
    secure: &std::sync::Mutex<std::collections::BTreeMap<nsh_core::NodeId, bool>>,
    field: &str,
) {
    let id = app.screen().id(field).expect("the field");
    assert_eq!(
        secure.lock().expect("input configs").get(&id),
        Some(&true),
        "{field} is masked"
    );
}

fn scenario(name: &str) -> (Headless, Probe) {
    start_scenario(1280.0, nsh_core::platform::Idiom::Desktop, name)
}

/// ProviderAuthTerminal: the program's output is shown and what is typed goes to it, in order,
/// without being echoed here; Cancel still ends the flow.
#[test]
fn auth_terminal_shows_output_and_sends_input_without_echo() {
    let (mut app, probe) = scenario("terminal");
    app.wait_for("role:button[Cancel]")
        .expect("terminal authentication is running");
    app.wait_for("Complete sign-in in the terminal below.")
        .expect("TS's terminal description");
    app.wait_for("Private prompt")
        .expect("the program's output is shown");
    app.type_text("label:Provider sign-in terminal", "hunter2")
        .expect("type into the sign-in terminal");
    app.press_key("Return").expect("submit the prompt");
    app.settle();
    let sent = calls(&mut app, &probe, "provider.auth.respond");
    let typed: String = sent
        .iter()
        .map(|call| {
            assert_eq!(call["instanceId"], "codex");
            assert_eq!(call["flowId"], "auth-flow");
            assert_eq!(call["interactionId"], "auth-interaction");
            assert_eq!(call["response"]["type"], "terminal");
            call["response"]["data"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(typed, "hunter2\r", "{sent:?}");
    assert!(
        !app.screen().shows("hunter2"),
        "typed input is never echoed locally"
    );
    app.press("role:button[Cancel]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.cancel"),
        [json!({"instanceId":"codex","flowId":"auth-flow"})]
    );
}

/// ProviderAuthenticationSection's callback form: the pasted URL goes to
/// `provider.auth.complete` for the running flow, is never opened here, and the field empties
/// once the server takes it.
#[test]
fn a_pasted_redirect_url_completes_the_browser_sign_in() {
    let (mut app, probe) = scenario("callback");
    let secure = observe_secure(&mut app);
    let field = "label:If the final localhost page does not load, paste its full URL here.";
    app.wait_for(field).expect("the callback form");
    assert_masked(&app, &secure, field);
    assert!(
        !app.screen().enabled("role:button[Continue]").unwrap(),
        "nothing to send yet"
    );
    let url = "http://127.0.0.1:1455/auth/callback?code=private-code&state=private-state";
    app.type_text(field, &format!("  {url} ")).unwrap();
    app.press("role:button[Continue]").unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.complete"),
        [json!({"instanceId":"codex","flowId":"auth-flow","callbackUrl":url})]
    );
    app.press_key("ctrl+shift+u").unwrap();
    assert!(
        !WIRE_LOGS.lock().expect("wire logs")[&probe.0].contains_key("OpenUrl"),
        "the pasted URL is never opened"
    );
    assert!(!app.screen().shows("private-code"));
}

/// A redirect URL the server refuses shows TS's wording (the error's `detail`), and the
/// draft stays for another try.
#[test]
fn a_refused_redirect_url_says_why() {
    let (mut app, probe) = scenario("callback-refused");
    let field = "label:If the final localhost page does not load, paste its full URL here.";
    app.wait_for(field).unwrap();
    app.type_text(
        field,
        "https://untrusted.invalid/auth/callback?code=c&state=bad",
    )
    .unwrap();
    app.press("role:button[Continue]").unwrap();
    app.wait_for("This redirect URL does not belong to the active ChatGPT sign-in.")
        .expect("the server's refusal");
    assert_eq!(calls(&mut app, &probe, "provider.auth.complete").len(), 1);
    assert!(
        app.screen().enabled("role:button[Continue]").unwrap(),
        "the draft stays"
    );
}

/// useSettings' interrupted write: a redirect URL whose reply is lost may have been used, so it
/// is reported as such and not sent again.
#[test]
fn a_redirect_url_lost_to_a_disconnect_is_not_sent_again() {
    let (mut app, probe) = scenario("callback-lost");
    let field = "label:If the final localhost page does not load, paste its full URL here.";
    app.wait_for(field).unwrap();
    app.type_text(field, "http://127.0.0.1:1455/auth/callback?code=c&state=s")
        .unwrap();
    app.press("role:button[Continue]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+d")
        .expect("disconnect after the URL reaches the server");
    app.wait_for_within(
        "Connection lost. The change may not have applied.",
        std::time::Duration::from_secs(3),
    )
    .expect("the unknown delivery is reported");
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.complete").len(),
        1,
        "never replayed"
    );
}

/// ManagedCodexSetup's "Having trouble signing in?": the masked redirect URL field finishes a
/// waiting ChatGPT sign-in.
#[test]
fn a_managed_sign_in_takes_a_pasted_redirect_url() {
    let (mut app, probe) = scenario("managed-waiting");
    let secure = observe_secure(&mut app);
    app.wait_for("role:button[Having trouble signing in?]")
        .expect("the managed fallback");
    assert!(
        !app.screen()
            .matches("label:If the final localhost page does not load, paste its full URL here.")
            .unwrap(),
        "a managed sign-in uses its own form"
    );
    app.press("role:button[Having trouble signing in?]")
        .unwrap();
    app.wait_for(
        "If sign-in doesn't return to T3 Code, paste the URL from the final localhost page.",
    )
    .unwrap();
    let url = "http://127.0.0.1:1455/auth/callback?code=private-code&state=private-state";
    app.type_text("label:ChatGPT sign-in redirect URL", url)
        .unwrap();
    assert_masked(&app, &secure, "label:ChatGPT sign-in redirect URL");
    assert!(!app.screen().texts().contains(&url), "the field is masked");
    app.press("role:button[Try sign-in in your browser]")
        .unwrap();
    app.press("role:button[Connect]").unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.complete"),
        [json!({"instanceId":"codex","flowId":"auth-flow","callbackUrl":url})]
    );
    assert_eq!(
        calls(&mut app, &probe, "OpenUrl"),
        [json!("https://signin.test/callback")],
        "only the sign-in page opens, never the pasted URL"
    );
}

/// ChatGptAccountPicker's "Remove connection" removes the chosen saved account.
#[test]
fn a_saved_chatgpt_connection_can_be_removed() {
    let (mut app, probe) = scenario("managed-saved");
    app.wait_for("role:button[Reconnect account]").unwrap();
    app.press("role:button[Reconnect account]").unwrap();
    app.wait_for("Reconnect ChatGPT").unwrap();
    app.press("role:button[Remove connection]").unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.removeMethod"),
        [json!({"instanceId":"codex","methodId":"chatgpt-profile:work"})]
    );
    assert!(calls(&mut app, &probe, "provider.auth.start").is_empty());
}

/// Without `providers:manage` the page offers no sign-in, sign-out or removal, and subscribes
/// to nothing that needs it.
#[test]
fn a_session_without_providers_manage_offers_no_auth_actions() {
    let (mut app, probe) = scenario("read-only");
    app.wait_for("Limited permissions").unwrap();
    app.wait_for("role:button[Select Fixture Codex]").unwrap();
    for control in [
        "role:button[Sign in]",
        "role:button[Sign out]",
        "role:button[Change account]",
        "role:button[Remove connection]",
    ] {
        assert!(!app.screen().matches(control).unwrap(), "{control}");
    }
    app.press_key("ctrl+shift+u").unwrap();
    assert!(
        !WIRE_LOGS.lock().expect("wire logs")[&probe.0].contains_key("provider.auth.subscribe"),
        "no sign-in state is read without providers:manage"
    );
}

#[test]
fn provider_update_keeps_hub_dialog_and_auth_subscription() {
    let (mut app, probe) = scenario("");
    app.wait_for("role:button[Sign out]").unwrap();
    app.press("role:button[Add hub]").unwrap();
    app.type_text("label:Hub URL", "https://draft.test")
        .unwrap();
    app.press_key("ctrl+shift+g").unwrap();
    assert!(app.screen().shows("Add a CLIProxyAPI hub"));
    assert_eq!(calls(&mut app, &probe, "provider.auth.subscribe").len(), 1);
    app.type_text("label:Management key", "fixture-key")
        .unwrap();
    app.press("role:dialog[Add a CLIProxyAPI hub] >> role:button[Add hub]")
        .unwrap();
    assert_eq!(
        calls(&mut app, &probe, "server.updateSettings")[0]["patch"]["usageLimitSources"]["cliproxy-draft.test"]
            ["url"],
        "https://draft.test"
    );
}

/// AddUsageLimitSourceDialog's SecretSourceInput: the management key can be a reference to a
/// configured provider, saved as that reference; an invalid one cannot be saved.
#[test]
fn a_hub_management_key_is_saved_as_a_reference() {
    let (mut app, probe) = scenario("secret-sources");
    app.wait_for("Usage providers").unwrap();
    app.press("role:button[Add hub]").unwrap();
    app.type_text("label:Hub URL", "https://vault-hub.test")
        .unwrap();
    app.press("role:combobox[Management key source]")
        .expect("the key's source select");
    app.press("role:option[Personal vault]").unwrap();
    app.type_text("label:Management key reference", "hub-key")
        .unwrap();
    app.wait_for("Use a 1Password reference like op://vault/item/field.")
        .expect("the definition's message");
    assert!(
        !app.screen()
            .enabled("role:dialog[Add a CLIProxyAPI hub] >> role:button[Add hub]")
            .unwrap(),
        "an invalid reference cannot be saved"
    );
    app.clear("label:Management key reference").unwrap();
    app.type_text(
        "label:Management key reference",
        "op://Private/Hub/management key",
    )
    .unwrap();
    app.press("role:dialog[Add a CLIProxyAPI hub] >> role:button[Add hub]")
        .unwrap();
    app.settle();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(
        updates.last().expect("the hub write")["patch"]["usageLimitSources"]["cliproxy-vault-hub.test"]
            ["managementKey"],
        json!({"provider":"vault","reference":"op://Private/Hub/management key"})
    );
}

/// AddUsageLimitSourceDialog saves once: a second Return while the dialog is closing does not
/// write the hub again, whether the key is typed or a reference (a reference stays in the
/// draft after the first save takes it).
#[test]
fn a_hub_is_saved_once_when_return_is_pressed_twice() {
    let (mut app, probe) = scenario("secret-sources");
    app.wait_for("Usage providers").unwrap();
    app.press("role:button[Add hub]").unwrap();
    app.type_text("label:Hub URL", "https://double-ref.test")
        .unwrap();
    app.press("role:combobox[Management key source]")
        .expect("the key's source select");
    app.press("role:option[Personal vault]").unwrap();
    app.type_text("label:Management key reference", "op://Private/Hub/key")
        .unwrap();
    app.press_keys(&["Return", "Return"]).unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "server.updateSettings").len(),
        1,
        "one hub write for one dialog"
    );
}

/// useSettings' updateSettings: a hub write whose reply is lost to a disconnect still says so
/// after the reconnect rebuilds the page.
#[test]
fn a_hub_write_lost_to_a_disconnect_is_reported() {
    let (mut app, _probe) = scenario("hub-disconnect");
    app.wait_for("Usage providers").unwrap();
    app.press("role:button[Add hub]").unwrap();
    app.type_text("label:Hub URL", "https://lost-hub.test")
        .unwrap();
    app.type_text("label:Management key", "hub-key").unwrap();
    app.press("role:dialog[Add a CLIProxyAPI hub] >> role:button[Add hub]")
        .unwrap();
    app.settle();
    app.press_key("ctrl+shift+d")
        .expect("disconnect after the write reaches the server");
    app.wait_for_within(
        "Connection lost. The change may not have applied.",
        std::time::Duration::from_secs(3),
    )
    .expect("the unknown delivery is reported");
    assert!(
        !app.screen().shows("Could not update usage providers"),
        "a lost reply is a warning, not a failure"
    );
}

#[test]
fn a_hub_offers_no_key_source_without_secret_references() {
    let (mut app, _probe) = scenario("");
    app.wait_for("role:button[Sign out]").unwrap();
    app.press("role:button[Add hub]").unwrap();
    app.wait_for("label:Management key").unwrap();
    assert!(
        !app.screen()
            .matches("role:combobox[Management key source]")
            .unwrap()
    );
}

#[test]
fn authorization_url_without_interaction_opens_browser() {
    let (mut app, probe) = scenario("fallback");
    app.wait_for("role:button[Open browser]").unwrap();
    app.press("role:button[Open browser]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "OpenUrl"),
        [json!("https://signin.test/fallback")]
    );
}

#[test]
fn successful_auth_with_unknown_provider_status_is_signed_in() {
    let (mut app, _probe) = scenario("signed-in");
    app.wait_for("role:button[Sign out]").unwrap();
    assert!(app.screen().shows("Signed in."));
}

#[test]
fn refused_browser_consent_does_not_open_the_url() {
    let (mut app, probe) = scenario("consent-denied");
    app.wait_until("sign-in loaded", nsh_testing::WAIT, |screen| {
        screen
            .accessibility_state("role:button[Sign in]")
            .is_ok_and(|state| !state.disabled)
    })
    .unwrap();
    app.press("role:button[Sign in]").unwrap();
    app.press("role:button[Open sign-in page]").unwrap();
    // TS shows a ProviderSetupError as its detail.
    app.wait_for("Consent refused").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.start"),
        [json!({"instanceId":"codex"})]
    );
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.respond"),
        [json!({
            "instanceId":"codex","flowId":"auth-flow","interactionId":"auth-interaction",
            "response":{"type":"browser","action":"accept"}
        })]
    );
    app.press_key("ctrl+shift+u").unwrap();
    assert!(!WIRE_LOGS.lock().expect("wire logs")[&probe.0].contains_key("OpenUrl"));
}

#[test]
fn remote_managed_sign_in_explains_why_it_is_disabled() {
    let (mut app, _probe) = scenario("remote-managed");
    app.wait_for("ChatGPT sign-in is unavailable on this remote connection.")
        .unwrap();
}

#[test]
fn install_update_cancel_and_confirm_remove() {
    let (mut app, probe) = scenario("install");
    app.wait_for("role:button[Update runtime]").unwrap();
    app.press("role:button[Update runtime]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.install.start"),
        [json!({"instanceId":"codex"})]
    );
    app.wait_for("Downloading 1.0 MB of 3.0 MB.").unwrap();
    app.press("role:button[Cancel installation]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.install.cancel"),
        [json!({"instanceId":"codex","operationId":"install-operation"})]
    );
    app.press("role:button[Remove runtime]").unwrap();
    assert!(calls(&mut app, &probe, "provider.install.remove").is_empty());
    app.press("role:button[Confirm]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.install.remove"),
        [json!({"instanceId":"codex"})]
    );
}

#[test]
fn model_actions_migrate_device_preferences() {
    let (mut app, probe) = scenario("model-prefs");
    app.wait_for("role:button[Move Other Model down]").unwrap();
    app.press("role:button[Move Other Model down]").unwrap();
    app.press("role:switch[Enable Fixture Model]").unwrap();
    app.press("role:button[Remove legacy-favorite from favorites]")
        .unwrap();
    let requests = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(requests.len(), 3);
    let migration = json!({
        "favorites":[{"provider":"codex","model":"legacy-favorite"}],
        "providerModelPreferences":{"codex":{"hiddenModels":["legacy-hidden"],"modelOrder":["other-model","fixture-model"]}}
    });
    for request in &requests {
        assert_eq!(request["patch"]["migrateModelPreferences"], migration);
    }
    assert_eq!(
        requests[0]["patch"]["setProviderModelOrder"],
        json!({"provider":"codex","modelOrder":["legacy-favorite","fixture-model","other-model"]})
    );
    assert_eq!(
        requests[1]["patch"]["setModelsHidden"],
        json!([{"provider":"codex","model":"fixture-model","hidden":true}])
    );
    assert_eq!(
        requests[2]["patch"]["setModelFavorites"],
        json!([{"provider":"codex","model":"legacy-favorite","favorite":false}])
    );
}

#[test]
fn deleting_registry_instance_cleans_up_managed_binary() {
    let (mut app, probe) = scenario("acp");
    app.wait_for("role:button[Select Registry Fixture]")
        .unwrap();
    app.press("role:button[Select Registry Fixture]").unwrap();
    app.press("role:button[Delete provider instance]").unwrap();
    app.press("role:button[Confirm]").unwrap();
    let settings = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(
        settings[0]["providerInstanceMutation"],
        json!({"operation":"remove","instanceId":"registry-fixture"})
    );
    assert_eq!(
        calls(&mut app, &probe, "server.uninstallAcpRegistryManagedBinary"),
        [json!({"agentId":"registry-agent"})]
    );
}

#[test]
fn refresh_rpc_failure_does_not_show_a_toast() {
    let (mut app, probe) = desktop();
    app.wait_for("role:button[Select Fixture Codex]").unwrap();
    app.press("role:button[Refresh provider status]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "server.refreshProviders"),
        [json!({"refreshModels":true,"reloadSecrets":true})]
    );
    assert!(!app.screen().shows("Could not refresh provider status"));
}

#[test]
fn sign_out_uses_the_selected_instance() {
    let (mut app, probe) = phone();
    app.wait_until("sign-out loaded", nsh_testing::WAIT, |screen| {
        screen
            .accessibility_state("role:button[Sign out]")
            .is_ok_and(|state| !state.disabled)
    })
    .unwrap();
    app.press("role:button[Sign out]").unwrap();
    assert!(calls(&mut app, &probe, "provider.auth.logout").is_empty());
    app.press("role:button[Confirm]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.logout"),
        [json!({"instanceId":"codex"})]
    );
}

#[test]
fn managed_chatgpt_sign_in_uses_the_server_callback() {
    let (mut app, probe) = scenario("managed");
    app.wait_for("Installed.").unwrap();
    app.press("role:button[Continue with ChatGPT]").unwrap();
    app.wait_until(
        "managed sign-in opened the browser",
        nsh_testing::WAIT,
        |_| {
            WIRE_LOGS
                .lock()
                .unwrap()
                .get(&probe.0)
                .is_some_and(|log| log.contains_key("OpenUrl"))
        },
    )
    .unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.start"),
        [json!({
            "instanceId":"codex","methodId":"chatgpt","callbackMode":"server"
        })],
        "install calls: {:?}; visible text: {:?}",
        calls(&mut app, &probe, "provider.install.subscribe"),
        app.screen().texts()
    );
    assert_eq!(
        calls(&mut app, &probe, "OpenUrl"),
        [json!("https://signin.test/consent")]
    );
}

/// ManagedCodexSetup: with a saved account, "Use a different account" signs in with another.
#[test]
fn managed_chatgpt_sign_in_uses_the_chosen_method() {
    let (mut app, probe) = scenario("managed-saved");
    app.wait_for("Installed.").unwrap();
    assert!(
        !app.screen()
            .matches("role:combobox[Sign-in method]")
            .unwrap(),
        "a managed ChatGPT row picks with its buttons"
    );
    app.press("role:button[Use a different account]").unwrap();
    app.wait_until("sign-in started", nsh_testing::WAIT, |_| {
        WIRE_LOGS
            .lock()
            .unwrap()
            .get(&probe.0)
            .is_some_and(|log| log.contains_key("OpenUrl"))
    })
    .unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.start"),
        [json!({
            "instanceId":"codex","methodId":"chatgpt-change-account","callbackMode":"server"
        })]
    );
}

#[test]
fn acp_controls_list_import_and_delete_native_sessions() {
    let (mut app, probe) = scenario("acp");
    app.wait_for("role:button[Select Registry Fixture]")
        .unwrap();
    app.press("role:button[Select Registry Fixture]").unwrap();
    app.press("role:button[List sessions]").unwrap();
    app.wait_for("Native fixture").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "server.listAcpRegistrySessions"),
        [json!({
            "instanceId":"registry-fixture","projectId":"project"
        })]
    );
    app.press_key("ctrl+shift+g").unwrap();
    app.press("role:button[Import]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "server.importAcpRegistrySession"),
        [json!({
            "instanceId":"registry-fixture","projectId":"project","sessionId":"native-session","title":"Native fixture"
        })]
    );
    app.press("role:button[List sessions]").unwrap();
    app.press("role:button[Delete]").unwrap();
    app.press("role:button[Confirm]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "server.deleteAcpRegistrySession"),
        [json!({
            "instanceId":"registry-fixture","projectId":"project","sessionId":"native-session"
        })]
    );
}

#[test]
fn project_provider_toggle_and_reset_write_overrides() {
    let (mut app, probe) = scenario("project-overrides");
    app.wait_for("role:button[Select Fixture Codex]").unwrap();
    app.press("role:button[Project scope: All projects]")
        .unwrap();
    app.press("role:menuitemradio[Project]").unwrap();
    app.press("role:switch[Enable Fixture Codex]").unwrap();
    app.press("role:button[Reset to the device setting]")
        .unwrap();
    let requests = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0]["patch"]["projectSettingsOverrides"],
        json!({
            "project":{"providerInstances":{"codex":{"enabled":true}}}
        })
    );
    assert_eq!(
        requests[1]["patch"]["projectSettingsOverrides"],
        json!({"project":null})
    );
}

#[test]
fn provider_reset_refuses_the_replacement_session() {
    let (mut app, probe) = start_scenario(
        1280.0,
        nsh_core::platform::Idiom::Desktop,
        "reconnect-confirmation",
    );
    app.wait_for("role:button[Reset provider settings]")
        .unwrap();
    app.press("role:button[Reset provider settings]").unwrap();
    app.wait_for("role:button[Confirm]").unwrap();
    app.press_key("ctrl+shift+r").unwrap();
    app.wait_for("Provider environment reconnected").unwrap();
    app.press("role:button[Confirm]").unwrap();

    assert!(calls(&mut app, &probe, "server.updateSettings").is_empty());
    assert!(!app.screen().shows("Could not update provider instance"));
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("an informational refusal");
}

#[test]
fn reset_add_and_custom_model_send_the_instance_mutations() {
    let (mut app, probe) = desktop();
    app.wait_for("role:button[Reset provider settings]")
        .unwrap();
    app.press("role:button[Reset provider settings]").unwrap();
    app.press("role:button[Confirm]").unwrap();
    app.press("role:button[Add custom model]").unwrap();
    app.type_text("label:Model ID", " custom.fixture ").unwrap();
    app.press_key("ctrl+shift+g").unwrap();
    app.press("role:button[Add model]").unwrap();
    app.press("role:button[Add provider]").unwrap();
    app.type_text("label:Instance ID", " fixture-extra ")
        .unwrap();
    app.press("role:button[Add provider] >> nth=1").unwrap();
    let requests = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0]["providerInstanceMutation"],
        json!({"operation":"remove","instanceId":"codex"})
    );
    assert_eq!(
        requests[1]["providerInstanceMutation"]["instance"]["config"]["customModels"],
        json!(["custom.fixture"])
    );
    assert_eq!(
        requests[2]["providerInstanceMutation"]["operation"],
        "create"
    );
    assert_eq!(
        requests[2]["providerInstanceMutation"]["instanceId"],
        "fixture-extra"
    );
}

#[test]
fn load_weight_chooses_the_device_setting() {
    let (mut app, probe) = desktop();
    app.wait_for("Load balancing").unwrap();
    let toggle = "role:switch[Automatically balance load]";
    if app.screen().accessibility_state(toggle).unwrap().checked != Some(Checked::True) {
        app.press(toggle).unwrap();
    }
    app.press("role:combobox[Fake host load preference] >> nth=1")
        .unwrap();
    app.press("role:option[Manual only]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "loadBalancingWeights").last(),
        Some(&json!({"second-provider-machine":0}))
    );
    assert!(calls(&mut app, &probe, "server.updateSettings").is_empty());
}

#[test]
fn invalid_browser_url_cannot_send_consent() {
    let (mut app, probe) = scenario("invalid-url");
    app.wait_for("role:button[Open sign-in page]").unwrap();
    assert!(
        app.screen()
            .accessibility_state("role:button[Open sign-in page]")
            .unwrap()
            .disabled
    );
    assert!(app.press("role:button[Open sign-in page]").is_err());
    assert!(calls(&mut app, &probe, "provider.auth.respond").is_empty());
    assert!(!WIRE_LOGS.lock().expect("wire logs")[&probe.0].contains_key("OpenUrl"));
}

#[test]
fn blocked_provider_controls_explain_the_managed_policy() {
    let (mut app, _probe) = scenario("policy");
    app.wait_for("Disabled by policy").unwrap();
    app.wait_for("The display name is locked by policy.")
        .unwrap();
    assert!(
        app.screen()
            .accessibility_state("role:switch[Enable Fixture Codex]")
            .unwrap()
            .disabled
    );
    assert!(
        app.screen()
            .accessibility_state("label:Display name")
            .unwrap()
            .disabled
    );
}

#[test]
fn renamed_provider_preserves_the_credentials_draft() {
    let (mut app, probe) = scenario("draft-credentials");
    app.wait_for("label:API key").unwrap();
    app.type_text("label:API key", "fixture-secret").unwrap();
    app.press_key("ctrl+shift+g").unwrap();
    app.wait_for("role:button[Select Renamed Codex]").unwrap();
    app.press("role:button[Connect]").unwrap();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.respond"),
        [json!({
            "instanceId":"codex","flowId":"auth-flow","interactionId":"auth-interaction",
            "response":{"type":"credentials","values":{"apiKey":"fixture-secret"}}
        })]
    );
}

/// A provider write whose reply is lost to a disconnect may have applied: the shared warning,
/// not a failure toast.
#[test]
fn a_provider_write_lost_to_a_disconnect_is_reported() {
    let (mut app, _probe) = scenario("hub-disconnect");
    app.wait_for("role:switch[Enable Fixture Codex]").unwrap();
    app.press("role:switch[Enable Fixture Codex]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+d")
        .expect("disconnect after the write reaches the server");
    app.wait_for_within(
        "Connection lost. The change may not have applied.",
        std::time::Duration::from_secs(3),
    )
    .expect("the unknown delivery is reported");
    assert!(!app.screen().shows("Could not update provider instance"));
}

/// Sign out is bound as its confirmation opens: an answer given after a reconnect is refused
/// with the shared wording and nothing is sent.
#[test]
fn a_sign_out_confirmed_after_a_reconnect_is_refused() {
    let (mut app, probe) = desktop();
    app.wait_until("sign-out loaded", nsh_testing::WAIT, |screen| {
        screen
            .accessibility_state("role:button[Sign out]")
            .is_ok_and(|state| !state.disabled)
    })
    .unwrap();
    app.press("role:button[Sign out]").unwrap();
    app.wait_for("role:button[Confirm]").unwrap();
    app.press_key("ctrl+shift+r").unwrap();
    app.wait_for("Provider environment reconnected").unwrap();
    app.press("role:button[Confirm]").unwrap();
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("the shared session refusal");
    assert!(calls(&mut app, &probe, "provider.auth.logout").is_empty());
}

/// AddCodexAccountDialog: the account is its own managed Codex instance named after it, made
/// on the session the dialog opened on; the dialog then follows its setup.
#[test]
fn a_chatgpt_account_is_added_as_its_own_managed_instance() {
    let (mut app, probe) = desktop();
    app.wait_for("role:button[Add provider]").unwrap();
    app.press("role:button[Add provider]").unwrap();
    app.press("role:combobox[Provider]").unwrap();
    app.press("role:option[Codex]").unwrap();
    app.press("role:button[Continue with ChatGPT]").unwrap();
    app.wait_for("Add ChatGPT account").unwrap();
    app.wait_for("Each account has its own Codex instance and sign-in. Choose the other account on the sign-in page.")
        .unwrap();
    app.wait_for("We do not recommend managing multiple Codex accounts in T3 Code.")
        .expect("an authenticated Codex is already set up");
    app.clear("label:Account name").unwrap();
    assert!(
        !app.screen().enabled("role:button[Continue]").unwrap(),
        "an account needs a name"
    );
    app.type_text("label:Account name", " Work ").unwrap();
    app.press("role:button[Continue]").unwrap();
    app.wait_for("ChatGPT - Work").expect("the account's title");
    app.wait_for("Preparing managed setup.").unwrap();
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 1, "{updates:?}");
    let mutation = &updates[0]["providerInstanceMutation"];
    assert_eq!(mutation["operation"], "create");
    let id = mutation["instanceId"].as_str().expect("instance id");
    assert!(
        id.starts_with("codex_") && id.len() == "codex_".len() + 36,
        "{id}"
    );
    assert_eq!(
        mutation["instance"],
        json!({
            "driver":"codex","displayName":"ChatGPT - Work","enabled":true,
            "config":{"enabled":true,"setupMode":"managed"}
        })
    );
    app.press("role:button[Finish later]").unwrap();
    app.wait_for_gone(
        "Preparing managed setup.",
        std::time::Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!(calls(&mut app, &probe, "server.updateSettings").len(), 1);
}

/// ProviderAuthTerminal: once a send fails, what was typed behind it is dropped, never sent
/// later, and the terminal says it is no longer available.
#[test]
fn terminal_input_queued_behind_a_failed_send_is_dropped() {
    let (mut app, probe) = scenario("terminal-refused");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "a")
        .unwrap();
    app.settle();
    app.type_text("label:Provider sign-in terminal", "b")
        .unwrap();
    app.settle();
    let sent = calls(&mut app, &probe, "provider.auth.respond");
    assert_eq!(sent.len(), 1, "one send in flight: {sent:?}");
    app.press_key("ctrl+shift+e")
        .expect("refuse the first send");
    app.wait_for("The provider sign-in terminal is no longer available.")
        .unwrap();
    app.settle();
    let sent = calls(&mut app, &probe, "provider.auth.respond");
    assert_eq!(sent.len(), 1, "the queued input is dropped: {sent:?}");
    assert!(!app.screen().shows("The sign-in program exited."));
    // What is typed next goes alone: the dropped input never follows it.
    app.type_text("label:Provider sign-in terminal", "c")
        .unwrap();
    app.settle();
    let sent = calls(&mut app, &probe, "provider.auth.respond");
    let typed: Vec<_> = sent
        .iter()
        .filter(|call| call["response"].get("size").is_none())
        .map(|call| {
            call["response"]["data"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(typed, ["c"], "{sent:?}");
}

/// AddCodexAccountDialog adds one account for one Continue: a second Return while the first is
/// on its way adds nothing.
#[test]
fn a_chatgpt_account_is_added_once_for_a_double_return() {
    let (mut app, probe) = desktop();
    app.wait_for("role:button[Add provider]").unwrap();
    app.press("role:button[Add provider]").unwrap();
    app.press("role:combobox[Provider]").unwrap();
    app.press("role:option[Codex]").unwrap();
    app.press("role:button[Continue with ChatGPT]").unwrap();
    app.wait_for("label:Account name").unwrap();
    app.type_text("label:Account name", " two").unwrap();
    app.press_keys(&["Return", "Return"]).unwrap();
    app.wait_for("ChatGPT - Personal two").unwrap();
    app.settle();
    assert_eq!(calls(&mut app, &probe, "server.updateSettings").len(), 1);
}

/// The terminal sizes sent as `provider.auth.respond`, in order.
fn sent_sizes(app: &mut Headless, probe: &Probe) -> Vec<Value> {
    calls_opt(app, probe, "provider.auth.respond")
        .iter()
        .filter_map(|call| call["response"].get("size").cloned())
        .collect()
}

/// `typed` input sent as `provider.auth.respond`, resizes left out.
fn typed(app: &mut Headless, probe: &Probe) -> Vec<String> {
    calls_opt(app, probe, "provider.auth.respond")
        .iter()
        .filter(|call| call["response"].get("size").is_none())
        .filter_map(|call| call["response"]["data"].as_str().map(ToOwned::to_owned))
        .collect()
}

/// Each saved connection can be removed in one open picker, each on the session the picker
/// opened on.
#[test]
fn each_saved_connection_can_be_removed_from_one_picker() {
    let (mut app, probe) = scenario("managed-saved-two");
    app.wait_for("role:button[Reconnect account]").unwrap();
    app.press("role:button[Reconnect account]").unwrap();
    app.wait_for("home@example.com").unwrap();
    app.press("role:button[Remove connection]").unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.removeMethod"),
        [json!({"instanceId":"codex","methodId":"chatgpt-profile:work"})]
    );
    app.wait_until("work removed", nsh_testing::WAIT, |screen| {
        !screen.shows("work@example.com")
    })
    .unwrap();
    app.press("role:button[Remove connection]").unwrap();
    app.settle();
    assert_eq!(
        calls(&mut app, &probe, "provider.auth.removeMethod"),
        [
            json!({"instanceId":"codex","methodId":"chatgpt-profile:work"}),
            json!({"instanceId":"codex","methodId":"chatgpt-profile:home"}),
        ]
    );
    assert!(
        !app.screen()
            .shows("Connection or selection changed. Review and try again.")
    );
}

/// ChatGptAccountPicker disables the accounts and Continue while a removal is on its way.
#[test]
fn continue_with_chatgpt_waits_for_a_removal() {
    let (mut app, _probe) = scenario("managed-saved-deferred");
    app.wait_for("role:button[Reconnect account]").unwrap();
    app.press("role:button[Reconnect account]").unwrap();
    app.wait_for("work@example.com").unwrap();
    assert!(
        app.screen()
            .enabled("role:button[Continue with ChatGPT]")
            .unwrap()
    );
    app.press("role:button[Remove connection]").unwrap();
    app.wait_until("removal in flight", nsh_testing::WAIT, |screen| {
        screen.enabled("role:button[Remove connection]") == Ok(false)
    })
    .unwrap();
    assert!(
        !app.screen()
            .enabled("role:button[Continue with ChatGPT]")
            .unwrap()
    );
    assert!(
        !app.screen()
            .enabled("role:radio[work@example.com]")
            .unwrap()
    );
}

/// A direct managed sign-in is bound to its session: a start whose reply is lost may have
/// applied, and says so with the shared wording.
#[test]
fn a_lost_direct_sign_in_reply_is_reported() {
    let (mut app, probe) = scenario("managed-direct-lost");
    app.wait_for("Installed.").unwrap();
    app.press("role:button[Continue with ChatGPT]").unwrap();
    for _ in 0..40 {
        if !calls_opt(&mut app, &probe, "provider.auth.start").is_empty() {
            break;
        }
        app.settle();
    }
    assert_eq!(calls_opt(&mut app, &probe, "provider.auth.start").len(), 1);
    app.press_key("ctrl+shift+d").unwrap();
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("the shared lost-reply warning");
    assert_eq!(calls(&mut app, &probe, "provider.auth.start").len(), 1);
}

/// Long terminal input goes in chunks no longer than one response takes, never split inside a
/// character, and stays out of storage and the screen.
#[test]
fn long_terminal_input_is_chunked_and_kept_private() {
    let (mut app, probe) = scenario("terminal");
    app.wait_for("Private prompt").unwrap();
    let big = format!("PRIV_TERMSECRET_{}😀{}", "a".repeat(4080), "b".repeat(100));
    let mut event = nsh_core::PasteEvent::default();
    event.plain = true;
    event.text = big.clone();
    app.paste("label:Provider sign-in terminal", &event)
        .unwrap();
    app.settle();
    let chunks = typed(&mut app, &probe);
    assert_eq!(
        chunks
            .iter()
            .map(|c| c.encode_utf16().count())
            .collect::<Vec<_>>(),
        [4096, 102]
    );
    assert_eq!(chunks.concat(), big);
    let stored = json!(calls_opt(&mut app, &probe, "storage_writes")).to_string();
    assert!(
        !stored.contains("PRIV_TERMSECRET_"),
        "typed input reached storage"
    );
    assert!(
        !app.screen()
            .texts()
            .iter()
            .any(|text| text.contains("PRIV_TERMSECRET_")),
        "typed input is shown"
    );
}

/// Cancel ends the terminal: input queued behind a send still on its way is never sent, and the
/// late reply does not bring the terminal back.
#[test]
fn terminal_input_queued_at_cancel_is_never_sent() {
    let (mut app, probe) = scenario("terminal-deferred");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "a")
        .unwrap();
    app.settle();
    app.type_text("label:Provider sign-in terminal", "QUEUED_AT_CANCEL")
        .unwrap();
    app.settle();
    // The terminal's first send (its size) is still on its way; everything typed waits.
    assert!(typed(&mut app, &probe).is_empty());
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+e").expect("answer the held send");
    app.settle();
    assert!(
        typed(&mut app, &probe).is_empty(),
        "nothing typed is sent after Cancel"
    );
    assert_eq!(calls(&mut app, &probe, "provider.auth.cancel").len(), 1);
    assert!(
        !app.screen()
            .matches("label:Provider sign-in terminal")
            .unwrap()
    );
}

/// Cancel stops the terminal at once: a held send answered before Cancel's own reply does not
/// release what was typed behind it.
#[test]
fn terminal_input_queued_while_cancel_is_on_its_way_is_never_sent() {
    let (mut app, probe) = scenario("terminal-cancelling");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "QUEUED_AT_CANCEL")
        .unwrap();
    app.settle();
    assert!(typed(&mut app, &probe).is_empty());
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    assert_eq!(calls(&mut app, &probe, "provider.auth.cancel").len(), 1);
    app.press_key("ctrl+shift+e").expect("answer the held send");
    app.settle();
    assert!(
        typed(&mut app, &probe).is_empty(),
        "nothing typed is sent once Cancel is pressed"
    );
}

/// ProviderAuthenticationSection: a Cancel the server refuses leaves the terminal open, and what
/// is typed next is sent. What was typed while Cancel was on its way stays dropped.
#[test]
fn a_refused_cancel_leaves_the_terminal_interactive() {
    let (mut app, probe) = scenario("terminal-cancel-refused");
    app.wait_for("Private prompt").unwrap();
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.type_text("label:Provider sign-in terminal", "WHILE_CANCELLING")
        .unwrap();
    app.settle();
    assert!(typed(&mut app, &probe).is_empty(), "held while cancelling");
    app.press_key("ctrl+shift+k").expect("refuse Cancel");
    app.wait_for("Temporary cancel glitch").unwrap();
    app.type_text("label:Provider sign-in terminal", "still-here")
        .unwrap();
    app.settle();
    assert_eq!(typed(&mut app, &probe).concat(), "still-here");
    assert_eq!(calls(&mut app, &probe, "provider.auth.cancel").len(), 1);
}

/// Input queued behind a send still on its way, and input typed while Cancel is on its way, are
/// dropped even when the server refuses Cancel before the held send is answered. Only what is
/// typed after the refusal is sent.
#[test]
fn a_refused_cancel_never_releases_input_queued_before_it() {
    let (mut app, probe) = scenario("terminal-cancel-refused-held");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "QUEUED_BEFORE_CANCEL")
        .unwrap();
    app.settle();
    // The terminal's first send (its size) is still on its way; what was typed waits.
    assert!(typed(&mut app, &probe).is_empty());
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.type_text("label:Provider sign-in terminal", "WHILE_CANCELLING")
        .unwrap();
    app.settle();
    app.press_key("ctrl+shift+k").expect("refuse Cancel");
    app.wait_for("Temporary cancel glitch").unwrap();
    app.press_key("ctrl+shift+e").expect("answer the held send");
    app.settle();
    assert!(
        typed(&mut app, &probe).is_empty(),
        "input from before the refusal was sent: {:?}",
        typed(&mut app, &probe)
    );
    app.type_text("label:Provider sign-in terminal", "still-here")
        .unwrap();
    app.settle();
    assert_eq!(typed(&mut app, &probe).concat(), "still-here");
    assert_eq!(calls(&mut app, &probe, "provider.auth.cancel").len(), 1);
}

/// The terminal is resized while Cancel is on its way and the server refuses Cancel: the
/// program learns the current size, as TS's resize queue never drops it.
#[test]
fn a_refused_cancel_sends_the_size_the_terminal_has_now() {
    let (mut app, probe) = scenario("terminal-cancel-refused");
    app.wait_for("Private prompt").unwrap();
    app.settle();
    let before = sent_sizes(&mut app, &probe);
    assert_eq!(before.len(), 1, "the size measured at mount");
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.set_viewport(size(px(640.0), px(1400.0))).unwrap();
    app.settle();
    assert_eq!(
        sent_sizes(&mut app, &probe),
        before,
        "held while cancelling"
    );
    app.press_key("ctrl+shift+k").expect("refuse Cancel");
    app.wait_for("Temporary cancel glitch").unwrap();
    app.settle();
    let after = sent_sizes(&mut app, &probe);
    assert_eq!(after.len(), 2, "the new size is sent: {after:?}");
    assert_ne!(
        after[1], before[0],
        "the size after the resize, not the old one"
    );
}

/// A resize queued behind a send still on its way reaches the program once Cancel is refused.
#[test]
fn a_refused_cancel_sends_a_size_queued_before_it() {
    let (mut app, probe) = scenario("terminal-cancel-refused-held");
    app.wait_for("Private prompt").unwrap();
    app.settle();
    // The size measured at mount is the held first send.
    let mounted = calls_opt(&mut app, &probe, "provider.auth.respond");
    app.set_viewport(size(px(640.0), px(1400.0))).unwrap();
    app.settle();
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+k").expect("refuse Cancel");
    app.wait_for("Temporary cancel glitch").unwrap();
    app.press_key("ctrl+shift+e").expect("answer the held send");
    app.settle();
    let sizes = sent_sizes(&mut app, &probe);
    assert!(
        sizes.len() > mounted.len() && sizes.last() != sizes.first(),
        "the size after the resize is sent: {sizes:?}"
    );
}

/// A Cancel that applied ends the terminal: a resize made while it was on its way is not sent.
#[test]
fn a_resize_during_a_cancel_that_applied_is_never_sent() {
    let (mut app, probe) = scenario("terminal-cancel-kept");
    app.wait_for("Private prompt").unwrap();
    app.settle();
    let before = sent_sizes(&mut app, &probe);
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.set_viewport(size(px(640.0), px(1400.0))).unwrap();
    app.settle();
    app.press_key("ctrl+shift+k").expect("answer Cancel");
    app.settle();
    assert_eq!(sent_sizes(&mut app, &probe), before);
}

/// A Cancel that succeeded stops the terminal, even while it is still shown.
#[test]
fn input_after_a_cancel_succeeded_is_never_sent() {
    let (mut app, probe) = scenario("terminal-cancel-kept");
    app.wait_for("Private prompt").unwrap();
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+k").expect("answer Cancel");
    app.settle();
    assert!(
        app.screen()
            .matches("label:Provider sign-in terminal")
            .unwrap(),
        "the reply still shows the terminal"
    );
    app.type_text("label:Provider sign-in terminal", "AFTER_CANCEL")
        .unwrap();
    app.settle();
    assert!(typed(&mut app, &probe).is_empty(), "nothing typed is sent");
}

/// A Cancel whose reply was lost may have applied: the terminal sends nothing more.
#[test]
fn input_after_a_lost_cancel_reply_is_never_sent() {
    let (mut app, probe) = scenario("terminal-cancel-lost");
    app.wait_for("Private prompt").unwrap();
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+k").expect("lose Cancel's reply");
    app.wait_for("Connection lost. The change may not have applied.")
        .unwrap();
    // The reconnect closes the terminal with its provider's panel.
    assert!(
        !app.screen()
            .matches("label:Provider sign-in terminal")
            .unwrap()
    );
    assert!(typed(&mut app, &probe).is_empty(), "nothing typed is sent");
}

/// A send refused after Cancel closed its terminal says nothing about the terminal.
#[test]
fn a_send_refused_after_cancel_reports_nothing() {
    let (mut app, probe) = scenario("terminal-refused");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "a")
        .unwrap();
    app.settle();
    // The terminal's first send (its size) is still on its way.
    assert!(typed(&mut app, &probe).is_empty());
    app.press("role:button[Cancel]").unwrap();
    app.settle();
    app.press_key("ctrl+shift+e").expect("refuse the held send");
    app.settle();
    assert!(
        !app.screen()
            .shows("The provider sign-in terminal is no longer available.")
    );
    assert!(!app.screen().shows("The sign-in program exited."));
    assert_eq!(calls(&mut app, &probe, "provider.auth.cancel").len(), 1);
}

/// A terminal closed by its flow finishing sends nothing that was queued in it.
#[test]
fn terminal_input_queued_when_the_sign_in_finishes_is_never_sent() {
    let (mut app, probe) = scenario("terminal-done");
    app.wait_for("Private prompt").unwrap();
    app.type_text("label:Provider sign-in terminal", "QUEUED_AT_FINISH")
        .unwrap();
    app.settle();
    assert!(typed(&mut app, &probe).is_empty());
    app.press_key("ctrl+shift+e").expect("finish the sign-in");
    app.settle();
    app.wait_until("terminal closed", nsh_testing::WAIT, |screen| {
        screen.matches("label:Provider sign-in terminal") == Ok(false)
    })
    .unwrap();
    app.settle();
    assert!(
        typed(&mut app, &probe).is_empty(),
        "nothing typed is sent once it closed"
    );
}

/// A pasted redirect URL never reaches storage, and two accounts with one name are two
/// instances.
#[test]
fn a_pasted_redirect_url_stays_out_of_storage_and_names_may_repeat() {
    let (mut app, probe) = scenario("callback");
    let field = "label:If the final localhost page does not load, paste its full URL here.";
    app.wait_for(field).unwrap();
    let url =
        "http://127.0.0.1:41234/auth/callback?code=SECRET_CB_CODE_99&state=SECRET_CB_STATE_99";
    app.type_text(field, url).unwrap();
    app.press("role:button[Continue]").unwrap();
    app.settle();
    assert!(
        calls_opt(&mut app, &probe, "OpenUrl").is_empty(),
        "the pasted URL is never opened"
    );
    assert!(
        !json!(calls_opt(&mut app, &probe, "storage_writes"))
            .to_string()
            .contains("SECRET_CB_CODE_99")
    );

    let (mut app, probe) = desktop();
    app.wait_for("role:button[Add provider]").unwrap();
    for _ in 0..2 {
        app.press("role:button[Add provider]").unwrap();
        app.press("role:combobox[Provider]").unwrap();
        app.press("role:option[Codex]").unwrap();
        app.press("role:button[Continue with ChatGPT]").unwrap();
        app.wait_for("label:Account name").unwrap();
        app.clear("label:Account name").unwrap();
        app.type_text("label:Account name", "WorkDup").unwrap();
        app.press("role:button[Continue]").unwrap();
        app.wait_for("Preparing managed setup.").unwrap();
        app.press("role:button[Finish later]").unwrap();
        app.wait_for_gone(
            "Preparing managed setup.",
            std::time::Duration::from_secs(5),
        )
        .unwrap();
    }
    let updates = calls(&mut app, &probe, "server.updateSettings");
    assert_eq!(updates.len(), 2);
    for update in &updates {
        assert_eq!(update["providerInstanceMutation"]["operation"], "create");
        assert_eq!(
            update["providerInstanceMutation"]["instance"]["displayName"],
            "ChatGPT - WorkDup"
        );
    }
    assert_ne!(
        updates[0]["providerInstanceMutation"]["instanceId"],
        updates[1]["providerInstanceMutation"]["instanceId"]
    );
}
