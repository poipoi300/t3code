//! The Devices settings route reads the selected environment's device state and writes real RPCs.
use crate::support::{DESKTOP, PHONE};
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::{collections::VecDeque, rc::Rc, sync::Mutex, time::Duration};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
    theme,
};

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    writable: bool,
    one_pool: bool,
    /// Device state and RPC replies for the tool and host actions.
    tools: u32,
}
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Tools {
    None,
    Operator,
    Watcher,
    UpdateRejected,
    UpdateDisconnected,
    SourcesWatcher,
    RetryRejected,
    Inspect,
    Busy,
    PendingLabels,
}

static FIXTURES: Mutex<()> = Mutex::new(());

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let scenario = match props.tools {
        0 => Tools::None,
        1 => Tools::Operator,
        2 => Tools::Watcher,
        3 => Tools::UpdateRejected,
        4 => Tools::UpdateDisconnected,
        5 => Tools::SourcesWatcher,
        6 => Tools::RetryRejected,
        7 => Tools::Inspect,
        8 => Tools::Busy,
        9 => Tools::PendingLabels,
        _ => panic!("unknown tool fixture"),
    };
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Settings(SettingsPage::Devices)));
    let owner = Owner::current();
    let spawn_task: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let server = FakeEnvironment::new("devices", spawn_task.clone());
    let mut scopes = vec!["orchestration:read", "preview:operate"];
    if props.writable {
        scopes.push("settings:write");
    }
    if !matches!(
        scenario,
        Tools::None | Tools::Watcher | Tools::SourcesWatcher
    ) {
        scopes.push("orchestration:operate");
    }
    server.set_permissions(&scopes);
    server.edit_config(|c|{c["settings"]["enableDeviceSupport"]=json!(true);c["settings"]["enableAgentDeviceAccess"]=json!(true);c["settings"]["simlockDeviceHostsEnabled"]=json!(true);
        c["settings"]["easDeviceHosts"]=json!([{"kind":"eas","id":"expo","label":"Expo team","accessToken":"********","maxSessionMinutes":30,"idleMinutes":10,"maxConcurrentSessions":2}]);
        c["settings"]["simlockDeviceHosts"]=json!([{"kind":"simlock","id":"pool","label":"Device lab","gatewayUrl":"https://pool.example.test","agentToken":"","maxLeases":2,"maxLeaseMinutes":60}]);
    });
    if props.one_pool {
        server.edit_config(|config| {
            config["settings"]["easDeviceHosts"] = json!([]);
            config["settings"]["simlockDeviceHosts"][0]["agentToken"] = json!("********");
        });
    }
    server.register("device.simlockIdentity", CallKind::Unary);
    let state = json!({"supportsEasHosts":true,"supportsSimlockHosts":true,"supportsToolInspection":true,
        "hostStatus":"ready","hostStatuses":{},"devices":[],"sessions":[],"hosts":[],"onboardingCompleted":true,"agentAccessEnabled":true,"hubBasePath":"/api/device-hub","revision":1});
    let mut state = state;
    if scenario != Tools::None {
        let tool = |installed: &[&str]| json!({"requiredVersion":"2.0.0","installedVersions":installed,"runningVersion":null});
        let tools = |installed: &[&str]| {
            let mut next = state.clone();
            next["supportsToolUpdate"] = json!(true);
            next["hosts"] = json!([{"id":"local","label":"This machine","kind":"local","agentDeviceInstalled":true,"hubInstalled":true,
                "platforms":[],"tools":{"hub":tool(installed),"agent":tool(&["2.0.0"])}}]);
            next
        };
        server.register("device.list", CallKind::Unary);
        match scenario {
            Tools::UpdateRejected | Tools::RetryRejected => {
                server.reply(
                    "device.list",
                    Err(json!({
                        "_tag":"DeviceOperationError",
                        "operation":"managed tool",
                        "reason":"request_failed",
                        "cause":null
                    })),
                );
            }
            Tools::UpdateDisconnected => {
                let reply = stored(server.defer_reply("device.list"));
                let host = server.clone();
                on_key("f9", move |_| {
                    assert_eq!(host.calls("device.list"), [json!({"updateTool":"hub"})]);
                    host.disconnect_sockets();
                    reply.with(|_| ());
                });
            }
            Tools::Inspect => server.reply("device.list", Ok(tools(&["1.1.0"]))),
            Tools::PendingLabels => {
                let pending = Rc::new(std::cell::RefCell::new(VecDeque::from([
                    server.defer_reply("device.list"),
                    server.defer_reply("device.list"),
                    server.defer_reply("device.list"),
                ])));
                on_key("f9", move |_| {
                    if let Some(reply) = pending.borrow_mut().pop_front() {
                        let _ = reply.send(Err(json!({
                            "_tag": "DeviceOperationError",
                            "operation": "managed tool",
                            "reason": "request_failed",
                            "cause": null
                        })));
                    }
                });
            }
            _ => server.reply("device.list", Ok(tools(&["2.0.0"]))),
        }
        state = tools(&["1.0.0"]);
    }
    if scenario == Tools::Busy {
        state["hostStatus"] = json!("installing");
        state["hostStatuses"] = json!({"local": {"status": "installing", "detail": null}});
    }
    if matches!(scenario, Tools::SourcesWatcher | Tools::RetryRejected) {
        server.edit_config(|config| {
            config["settings"]["deviceHosts"] =
                json!([{"kind":"ssh","id":"remote-ssh","label":"Remote Mac","target":"mac.test"}]);
        });
        state["hostStatus"] = json!("failed");
        state["hostStatuses"] = json!({"local":{"status":"failed","detail":"Local hub offline"},
                "remote-ssh":{"status":"failed","detail":"SSH failed"}});
        state["supportsHostRetry"] = json!(true);
    }
    if scenario == Tools::PendingLabels {
        state["hostStatus"] = json!("failed");
        state["hostStatuses"] = json!({"local":{"status":"failed","detail":"Local hub offline"}});
        state["supportsHostRetry"] = json!(true);
    }
    server.register("subscribeDeviceState", CallKind::Stream);
    server.stream_snapshot("subscribeDeviceState", vec![state.clone()]);
    server.register("device.configure", CallKind::Unary);
    server.reply("device.configure", Ok(state));
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawn_task.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawn_task(
        async move {
            pairing.await.expect("pair device settings");
        }
        .boxed_local(),
    );
    let observed = signal(String::new());
    let writes = server.clone();
    let check_server = writes.clone();
    let account_server = server.clone();
    on_key("ctrl+shift+e", move |_| {
        let saved = account_server.calls("server.updateSettings");
        if saved
            .last()
            .is_some_and(|p| p["patch"]["easDeviceHosts"][0]["accessToken"] == "********")
        {
            observed.set("Saved Expo credential preserved".into());
        }
    });
    on_key("ctrl+shift+i", move |_| {
        let checks = check_server.calls("device.simlockIdentity");
        let patches = check_server.calls("server.updateSettings");
        if checks.last() == Some(&json!({"gatewayUrl":"https://pool.example.test"})) {
            observed.set("Checked machine credential".into());
        } else if patches
            .last()
            .is_some_and(|p| p["patch"]["simlockDeviceHosts"][0]["agentToken"] == "********")
        {
            observed.set("Saved token preserved".into());
        } else {
            observed.set("Credential operation mismatch".into());
        }
    });
    on_key("ctrl+shift+p", move |_| {
        let calls = writes.calls("server.updateSettings");
        if let Some(pools) = calls
            .last()
            .and_then(|c| c["patch"]["simlockDeviceHosts"].as_array())
            && pools.len() == 2
            && pools[0]["id"] == "pool"
            && pools[1]["gatewayUrl"] == "https://second.example.test"
            && pools[1]["agentToken"] == "fixture-token"
        {
            observed.set("Added pool and preserved existing source".into());
        }
    });
    let listed = server.clone();
    on_key("ctrl+shift+l", move |_| {
        observed.set(format!("device.list {:?}", listed.calls("device.list")));
    });
    on_key("ctrl+shift+u", move |_| {
        let calls = server.calls("device.configure");
        observed.set(
            if calls == [json!({"enabled":false,"agentAccessEnabled":false})] {
                "Hub and agent access disabled".to_owned()
            } else {
                format!("{} configuration calls", calls.len())
            },
        );
    });
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    t3_ui::ui::toast::toast_provider(
        view()
            .flex_1()
            .child(text(move || observed.get()))
            .child(untracked(|| {
                shell::screen_for(SettingsPage::Devices, &client)
            })),
        t3_ui::ui::toast::Position::BottomRight,
    )
}
fn start(window: (f32, f32), writable: bool) -> Headless {
    start_with(window, writable, false)
}
fn start_with(window: (f32, f32), writable: bool, one_pool: bool) -> Headless {
    start_tools(window, writable, one_pool, Tools::None)
}
fn start_tools(window: (f32, f32), writable: bool, one_pool: bool, tools: Tools) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            writable,
            one_pool,
            tools: tools as u32,
        }))
    };
    config.environment.idiom = if window == PHONE {
        nsh_core::platform::Idiom::Phone
    } else {
        nsh_core::platform::Idiom::Desktop
    };
    Headless::start(config).expect("headless device route")
}
fn configure(window: (f32, f32)) {
    let mut app = start(window, true);
    app.wait_for("Expo team").expect("EAS source");
    app.wait_for("Device lab").expect("Simlock pool");
    app.press("role:switch[Device hub]").expect("disable hub");
    app.settle();
    app.press_key("ctrl+shift+u").expect("observe");
    app.wait_for("Hub and agent access disabled")
        .expect("one atomic device.configure");
}
#[test]
fn desktop_hub_and_sources() {
    configure(DESKTOP);
}
#[test]
fn phone_hub_and_sources() {
    configure(PHONE);
}
#[test]
fn read_only_device_settings() {
    for w in [DESKTOP, PHONE] {
        let mut app = start(w, false);
        app.wait_for("Expo team").expect("read state");
        assert!(
            !app.screen()
                .enabled("role:switch[Device hub]")
                .expect("hub switch")
        );
    }
}

#[test]
fn custom_simlock_source_saves_to_selected_environment() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true);
        app.wait_for("Device lab").expect("selected server sources");
        app.press("role:button[Add source]").expect("source menu");
        app.press("role:menuitem[Simlock pool (alpha)]")
            .expect("new pool");
        app.wait_for("Add Simlock host").expect("editor");
        assert!(
            !app.screen()
                .enabled("role:button[Save host]")
                .expect("initial validation")
        );
        app.type_text("label:Gateway URL", "https://second.example.test")
            .expect("set gateway");
        app.type_text("label:Agent token", "fixture-token")
            .expect("set agent token");
        app.press("role:button[Save host]")
            .expect("commit new source");
        app.settle();
        app.press_key("ctrl+shift+p")
            .expect("inspect real settings command");
        app.wait_for("Added pool and preserved existing source")
            .expect("scoped source patch");
    }
}

#[test]
fn emptying_a_trial_token_preserves_saved_credential() {
    for window in [DESKTOP, PHONE] {
        let mut app = start_with(window, true, true);
        app.wait_for("Device lab").expect("pool");
        app.press("role:button[Edit]").expect("edit pool");
        app.type_text("label:Agent token", "x")
            .expect("trial token");
        app.press_key("backspace").expect("erase trial");
        app.press("role:button[Save host]").expect("save host");
        app.settle();
        app.press_key("ctrl+shift+i").expect("read commands");
        app.wait_for("Saved token preserved")
            .expect("untouched credential");
    }
}
#[test]
fn clearing_a_pool_token_checks_only_the_machine_credential() {
    for window in [DESKTOP, PHONE] {
        let mut app = start_with(window, true, true);
        app.wait_for("Device lab").expect("pool");
        app.press("role:button[Edit]").expect("edit pool");
        app.press("role:button[Clear agent token]")
            .expect("clear configured token");
        app.press("role:button[Check identity]")
            .expect("check cleared credential");
        app.settle();
        app.press_key("ctrl+shift+i").expect("read commands");
        app.wait_for("Checked machine credential")
            .expect("no saved host id or token");
    }
}

#[test]
fn uncommitted_reference_selection_preserves_saved_expo_token() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true);
        app.wait_for("Expo team").expect("Expo host");
        app.press("role:button[Edit] >> nth=0")
            .expect("edit Expo host");
        app.wait_for("Edit EAS host").expect("Expo editor");
        app.press("role:button[Secret reference]")
            .expect("choose reference entry");
        app.press("role:button[Secret reference]")
            .expect("return to literal entry");
        app.press("role:button[Save host]")
            .expect("save without replacing token");
        app.settle();
        app.press_key("ctrl+shift+e").expect("read patch");
        app.wait_for("Saved Expo credential preserved")
            .expect("original token");
    }
}

#[test]
fn an_operator_updates_the_stale_hub_once_and_the_row_follows_the_new_state() {
    let mut app = start_tools(DESKTOP, true, false, Tools::Operator);
    app.wait_for("role:button[Update]")
        .expect("hub is behind its required version");
    app.press("role:button[Update]").expect("update the hub");
    app.wait_for_gone("role:button[Update]", std::time::Duration::from_secs(5))
        .expect("the answer installed the required version");
    app.press_key("ctrl+shift+l").expect("observe");
    app.wait_for("device.list [Object {\"updateTool\": String(\"hub\")}]")
        .expect("exactly one update call");
}

#[test]
fn a_watcher_cannot_send_a_tool_update() {
    let mut app = start_tools(DESKTOP, true, false, Tools::Watcher);
    app.wait_for("role:button[Update]")
        .expect("offered by the state");
    app.press("role:button[Update]").expect("press");
    app.settle();
    app.press_key("ctrl+shift+l").expect("observe");
    app.wait_for("device.list []")
        .expect("nothing reached the host");
}

const DEVICE_ERROR: &str = "Device managed tool failed: Could not communicate with device support. Try refreshing devices.";

#[test]
fn a_tool_update_failure_is_visible_with_the_details_closed() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::UpdateRejected);
    app.wait_for("role:button[Update]").expect("update offered");
    app.press("role:button[Update]").expect("update");
    app.wait_for_within(DEVICE_ERROR, Duration::from_secs(3))
        .expect("inline update error");
}

#[test]
fn a_tool_update_that_loses_its_connection_leaves_visible_feedback() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::UpdateDisconnected);
    app.wait_for("role:button[Update]").expect("update offered");
    app.press("role:button[Update]").expect("update");
    app.press_key("f9")
        .expect("disconnect after the update reaches the server");
    app.wait_for("text:/Version unknown/")
        .expect("disconnected page rebuilt");
    app.wait_for_within(
        "Connection lost. The change may not have applied.",
        Duration::from_secs(3),
    )
    .expect("unknown delivery survives the page rebuild");
}

#[test]
fn a_failed_host_retry_surfaces_the_device_error() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::RetryRejected);
    app.wait_for("Local hub offline").expect("failed host");
    app.press("role:button[Retry] >> nth=0")
        .expect("retry the local host");
    app.wait_for_within(DEVICE_ERROR, Duration::from_secs(3))
        .expect("retry error shown");
}

#[test]
fn read_only_watchers_cannot_refresh_local_sources() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, false, false, Tools::SourcesWatcher);
    app.wait_for("role:button[Refresh]").expect("local refresh");
    assert!(
        app.press("role:button[Refresh]").is_err(),
        "watcher could refresh"
    );
}

#[test]
fn read_only_watchers_cannot_retry_ssh_sources() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, false, false, Tools::SourcesWatcher);
    app.wait_for("role:button[Retry] >> nth=1")
        .expect("SSH retry");
    assert!(
        app.press("role:button[Retry] >> nth=1").is_err(),
        "watcher could retry"
    );
    app.press_key("ctrl+shift+l").expect("inspect calls");
    app.wait_for("device.list []").expect("no RPC sent");
}

#[test]
fn the_version_details_trigger_tracks_the_version_after_inspection() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::Inspect);
    app.wait_for("role:button[Device hub: version 1.0.0. Show details]")
        .expect("initial version");
    app.press("role:button[Check versions] >> nth=0")
        .expect("inspect tools");
    app.wait_for_within(
        "role:button[Device hub: version 1.1.0. Show details]",
        Duration::from_secs(3),
    )
    .expect("updated accessible version");
}

#[test]
fn busy_device_support_disables_tool_updates_and_checks() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::Busy);
    app.wait_for("role:button[Update]").expect("update button");
    assert!(
        !app.screen()
            .enabled("role:button[Update]")
            .expect("update disabled while installing")
    );
    assert!(
        !app.screen()
            .enabled("role:button[Check versions] >> nth=0")
            .expect("check disabled while installing")
    );
}

#[test]
fn tool_and_retry_buttons_track_their_pending_labels() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start_tools(DESKTOP, true, false, Tools::PendingLabels);
    app.wait_for("role:button[Check versions] >> nth=0")
        .expect("check button");
    app.wait_for("role:button[Update]").expect("update button");
    app.wait_for("Local hub offline").expect("failed host");

    app.press("role:button[Check versions] >> nth=0")
        .expect("start check");
    app.wait_for_within("role:button[Checking…] >> nth=0", Duration::from_secs(3))
        .expect("checking label shown while inspect is pending");
    assert!(
        !app.screen()
            .enabled("role:button[Checking…] >> nth=0")
            .expect("checking button disabled")
    );
    app.press_key("f9").expect("resolve check");
    app.wait_for_within(
        "role:button[Check versions] >> nth=0",
        Duration::from_secs(3),
    )
    .expect("check label restored");

    app.press("role:button[Update]").expect("start update");
    app.wait_for_within("role:button[Updating…]", Duration::from_secs(3))
        .expect("updating label shown while update is pending");
    assert!(
        !app.screen()
            .enabled("role:button[Updating…]")
            .expect("updating button disabled")
    );
    app.press_key("f9").expect("resolve update");
    app.wait_for_within("role:button[Update]", Duration::from_secs(3))
        .expect("update label restored");

    app.press("role:button[Retry] >> nth=0")
        .expect("start host retry");
    app.wait_for_within("role:button[Retrying…]", Duration::from_secs(3))
        .expect("retrying label shown while retry is pending");
    assert!(
        !app.screen()
            .enabled("role:button[Retrying…]")
            .expect("retrying button disabled")
    );
    app.press_key("f9").expect("resolve retry");
    app.wait_for_within("role:button[Retry] >> nth=0", Duration::from_secs(3))
        .expect("retry label restored");
}
