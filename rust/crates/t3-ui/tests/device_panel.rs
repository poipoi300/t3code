use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::{rc::Rc, sync::Mutex};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, NOW},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::shell::panels::DeviceTarget,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    app::provide_client_services,
    runtime::{Rt, host::Choice},
    screens::panel::{Action, PanelRegistry, SurfaceKind, panel_host, right_panel_tabs},
    state::nav::{Navigator, Route},
    ui::toast::{Position, toast_provider},
};

static FIXTURES: Mutex<()> = Mutex::new(());
const STATE: &str = "subscribeDeviceState";
const LIST: &str = "device.list";

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Devices,
    Setup,
    OldHost,
    SwitchThread,
    ReplaceSession,
    RetryHost,
    CloseAfterSwitch,
    ReadOnly,
    ReadOnlyActive,
    Restricted,
    EmptyStream,
}

impl Scenario {
    fn mounts_active_device(self) -> bool {
        matches!(self, Self::CloseAfterSwitch | Self::ReadOnlyActive)
    }

    fn grants(self) -> &'static [&'static str] {
        match self {
            Self::Restricted => &["settings:write"],
            Self::ReadOnly | Self::ReadOnlyActive => &["orchestration:read"],
            _ => &[
                "orchestration:read",
                "orchestration:operate",
                "settings:write",
            ],
        }
    }
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    scenario: usize,
}

fn state(enabled: bool, onboarded: bool, open: bool) -> Value {
    let pixel = json!({"hostId":"mac","id":"pixel","platform":"android","name":"Pixel","version":"35","booted":open,"physical":false});
    let iphone = json!({"hostId":"mac","id":"iphone","platform":"ios","name":"iPhone","version":"18","booted":true,"physical":false});
    let mut sessions = vec![session("other")];
    if open {
        sessions.push(session("thread"));
    }
    json!({
        "hostStatus": if enabled { "idle" } else { "disabled" },
        "hostStatuses": {"mac":{"status":"ready"}},
        "devices":[pixel,iphone], "sessions":sessions,
        "bootingDevices":[{"hostId":"mac","id":"other","platform":"android","name":"Foreign device boot","version":"35","booted":false,"physical":false,"threadId":"other"}],
        "onboardingCompleted":onboarded, "agentAccessEnabled":false, "hubBasePath":"/api/device-hub","revision":1,
        "hosts":[
            {"id":"local","label":"This machine","kind":"local","agentDeviceInstalled":false,"hubInstalled":false,
                "platforms":[{"platform":"ios","available":false,"reason":"Xcode is missing"}]},
            {"id":"mac","label":"Remote Mac","kind":"ssh","agentDeviceInstalled":false,"hubInstalled":true,
                "platforms":[{"platform":"ios","available":true},{"platform":"android","available":true}]}
        ]
    })
}

fn session(thread: &str) -> Value {
    json!({"hostId":"mac","deviceId":"pixel","threadId":thread,"platform":"android","openedAt":NOW})
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let scenario = match props.scenario {
        0 => Scenario::Devices,
        1 => Scenario::Setup,
        2 => Scenario::OldHost,
        3 => Scenario::SwitchThread,
        4 => Scenario::ReplaceSession,
        5 => Scenario::RetryHost,
        6 => Scenario::CloseAfterSwitch,
        7 => Scenario::ReadOnly,
        8 => Scenario::ReadOnlyActive,
        9 => Scenario::Restricted,
        10 => Scenario::EmptyStream,
        _ => panic!("unknown fixture"),
    };
    t3_ui::theme::install(&Default::default());
    let owner = Owner::current();
    let run: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let host_server = FakeEnvironment::new("host", run.clone());
    host_server.set_permissions(scenario.grants());
    let ok = state(true, true, false);
    let verified = signal(false);
    let key = stored(ThreadKey {
        environment: EnvironmentId("host".into()),
        thread: ThreadId("thread".into()),
    });
    let navigator = Navigator::new(Route::Thread(key.get()));
    provide_context(navigator);
    if scenario != Scenario::OldHost {
        host_server.register(STATE, CallKind::Stream);
        for method in [
            LIST,
            "device.configure",
            "device.open",
            "device.close",
            "device.shutdown",
        ] {
            host_server.register(method, CallKind::Unary);
        }
        for _ in 0..5 {
            host_server.reply(LIST, Ok(ok.clone()));
        }
    }
    match scenario {
        Scenario::Devices | Scenario::SwitchThread | Scenario::ReplaceSession => {
            host_server.stream_snapshot(STATE, vec![ok.clone()]);
            if scenario == Scenario::Devices {
                host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
                host_server.stream_snapshot(STATE, vec![ok]);
            }
            let open = stored(Some(host_server.defer_reply("device.open")));
            host_server.reply("device.close", Ok(Value::Null));
            host_server.reply("device.shutdown", Ok(Value::Null));
            on_key("f8", move |_| {
                open.with(Option::take)
                    .expect("pending open")
                    .send(Ok(session("thread")))
                    .expect("open response received");
            });
            if scenario == Scenario::SwitchThread {
                on_key("f6", move |_| {
                    navigator.open(Route::Thread(ThreadKey {
                        thread: ThreadId("other".into()),
                        ..key.get()
                    }))
                });
            }
        }
        Scenario::Setup => {
            let updates = host_server.stream_updates(STATE);
            updates
                .unbounded_send(state(false, false, false))
                .expect("seed setup");
            host_server.reply("device.configure", Ok(state(true, false, false)));
            host_server.reply("device.configure", Ok(ok.clone()));
            let enabled = updates.clone();
            let before_enable = host_server.clone();
            on_key("f8", move |_| {
                assert!(
                    before_enable.calls(LIST).is_empty(),
                    "the disabled hub was probed"
                );
                enabled
                    .unbounded_send(state(true, false, false))
                    .expect("enable hub")
            });
            on_key("f7", move |_| {
                updates.unbounded_send(ok.clone()).expect("complete setup")
            });
        }
        Scenario::RetryHost => {
            let mut failed = ok;
            failed["hostStatuses"]["mac"] =
                json!({"status":"failed","detail":"Remote host refused startup"});
            let updates = host_server.stream_updates(STATE);
            updates.unbounded_send(failed.clone()).expect("failed host");
            failed["supportsHostRetry"] = json!(true);
            on_key("f8", move |_| {
                updates
                    .unbounded_send(failed.clone())
                    .expect("host now advertises retry")
            });
        }
        Scenario::CloseAfterSwitch => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            let close = stored(Some(host_server.defer_reply("device.close")));
            let started = host_server.clone();
            on_key("f6", move |_| {
                assert_eq!(started.calls("device.close").len(), 1);
                navigator.open(Route::Thread(ThreadKey {
                    thread: ThreadId("other".into()),
                    ..key.get()
                }));
            });
            on_key("f8", move |_| {
                close
                    .with(Option::take)
                    .expect("pending close")
                    .send(Ok(Value::Null))
                    .expect("close response received");
            });
        }
        Scenario::ReadOnly => {
            let mut read_only = ok;
            read_only["supportsHostRetry"] = json!(true);
            read_only["hostStatuses"]["local"] =
                json!({"status":"failed","detail":"Local device hub offline"});
            host_server.stream_snapshot(STATE, vec![read_only]);
        }
        Scenario::ReadOnlyActive => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
        }
        Scenario::EmptyStream => {
            drop(host_server.stream_updates(STATE));
            host_server.stream_snapshot(STATE, vec![ok]);
        }
        Scenario::OldHost | Scenario::Restricted => {}
    }
    let client_store = ClientStore::default();
    if scenario == Scenario::ReplaceSession {
        let store = client_store.clone();
        on_key("f6", move |_| {
            // Invalidate the session lease while the device request is in flight.
            store.begin_session(key.get().environment);
        });
    }
    let client = ClientRuntime::new(
        host_server.platform(),
        client_store.clone(),
        OrchestrationV2CreationSource::Web,
        run.clone(),
    );
    provide_context(Rt::new(
        client_store,
        Rc::new(client.clone()),
        Choice::Client,
    ));
    provide_client_services(&client);
    let host = panel_host();
    let registry = use_context::<PanelRegistry>().expect("workspace registry");
    let pair = client.pair(host_server.pairing());
    let paired = signal(false);
    run(async move {
        pair.await.expect("pair device fixture");
        paired.set(true);
    }
    .boxed_local());
    on_key("f9", move |_| {
        match scenario {
            Scenario::Devices => {
                assert_eq!(
                    host_server.calls("device.open"),
                    [
                        json!({"threadId":"thread","hostId":"mac","deviceId":"pixel","platform":"android"})
                    ]
                );
                assert_eq!(
                    host_server.calls("device.close"),
                    [
                        json!({"threadId":"thread","hostId":"mac","deviceId":"pixel","shutdown":true})
                    ]
                );
                assert_eq!(
                    host_server.calls("device.shutdown"),
                    [json!({"hostId":"mac","deviceId":"iphone","platform":"ios"})]
                );
                assert!(
                    host_server
                        .calls(LIST)
                        .iter()
                        .all(|payload| payload == &json!({}))
                );
            }
            Scenario::Setup => {
                assert_eq!(
                    host_server.calls("device.configure"),
                    [json!({"enabled":true}), json!({"onboardingCompleted":true})]
                );
                assert_eq!(
                    host_server.calls(LIST).len(),
                    1,
                    "one probe while setup is mounted"
                );
            }
            Scenario::RetryHost => {
                assert_eq!(
                    host_server.calls(LIST),
                    [json!({}), json!({"retryHostId":"mac"})]
                );
            }
            Scenario::OldHost | Scenario::Restricted => assert!(host_server.calls(LIST).is_empty()),
            Scenario::CloseAfterSwitch => {
                assert_eq!(host_server.calls("device.close").len(), 1);
                assert!(
                    host.panel(key.get()).with(|panel| panel
                        .surfaces
                        .iter()
                        .any(|surface| surface.id == "device:mac:pixel")),
                    "the late close dismissed the device tab"
                );
            }
            Scenario::ReadOnly | Scenario::ReadOnlyActive | Scenario::EmptyStream => {}
            Scenario::SwitchThread | Scenario::ReplaceSession => {
                assert_eq!(host_server.calls("device.open").len(), 1);
                assert!(!host.panel(key.get()).with(|panel| {
                    panel
                        .surfaces
                        .iter()
                        .any(|surface| surface.id.starts_with("device:"))
                }));
            }
        }
        verified.set(true);
    });
    let panel = host.panel(key.get());
    toast_provider(
        view()
            .w_full()
            .h_full()
            .child(when(paired, move || {
                nsh_base::button()
                    .accessibility_label("Mount device panel")
                    .on_press(move || {
                        if scenario.mounts_active_device() {
                            host.apply(
                                &key.get(),
                                Action::OpenDevice {
                                    target: DeviceTarget {
                                        host_id: "mac".into(),
                                        device_id: "pixel".into(),
                                        platform: "android".into(),
                                        name: "Pixel".into(),
                                    },
                                    automatic: false,
                                },
                            );
                        } else {
                            registry.open(SurfaceKind::Device, &key.get());
                        }
                    })
                    .child(text("Mount device panel"))
            }))
            .child(when(verified, || text("Verified device requests")))
            .child(when(
                move || panel.with(|p| p.is_open),
                move || right_panel_tabs(host, key.get(), registry, view()),
            )),
        Position::BottomRight,
    )
}

fn app(scenario: Scenario) -> Headless {
    let root = Root::new::<Fixture>(move || FixtureProps {
        scenario: scenario as usize,
    });
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(1440.0), px(900.0)),
        ..EngineConfig::new(root)
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("headless device panel");
    app.wait_for("role:button[Mount device panel]")
        .expect("paired host");
    app.press("role:button[Mount device panel]")
        .expect("open registered Device");
    app
}

fn verify(app: &mut Headless) {
    app.press_key("f9").expect("check wire calls");
    app.wait_for("Verified device requests")
        .expect("verified fixture");
}

#[test]
fn discovery_opens_refreshes_and_powers_off_devices_on_the_selected_host() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Devices);
    app.wait_for("Android Emulators")
        .expect("remote host counts as ready");
    app.wait_for("iOS Simulators").expect("iOS group");
    app.wait_for("Remote Mac · 35 · Stopped")
        .expect("host, version and state");
    assert!(!app.screen().shows("Foreign device boot"));
    app.press("role:button[Refresh devices]")
        .expect("refresh devices");
    app.press("role:button[Start Pixel]").expect("open Pixel");
    app.wait_for("Starting device…").expect("pending device");
    app.press_key("f8").expect("reply to open");
    app.wait_for("Device is open.")
        .expect("open device tab scoped to the thread");
    app.press("role:button[Power off device]")
        .expect("close and power off Pixel");
    app.press("role:button[Mount device panel]")
        .expect("reopen discovery");
    app.wait_for("role:button[Power off iPhone]")
        .expect("running device can be powered off");
    app.press("role:button[Power off iPhone]")
        .expect("power off running device directly");
    verify(&mut app);
}

#[test]
fn setup_walks_through_remote_readiness_and_finishes() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    assert!(
        app.screen()
            .matches("role:switch[Enable device hub]")
            .expect("switch selector")
    );
    app.press("role:switch[Enable device hub]")
        .expect("enable hub");
    app.press_key("f8").expect("host is ready");
    app.wait_for("Device hub is ready.")
        .expect("remote readiness");
    app.press("role:button[Continue]")
        .expect("step to simulator support");
    app.wait_for("Check simulator support")
        .expect("second step");
    app.wait_for("iOS unavailable")
        .expect("local host availability");
    app.wait_for("iOS available")
        .expect("remote host availability");
    app.press("role:button[Continue]")
        .expect("step to agent access");
    app.wait_for("role:switch[Allow agents to control devices]")
        .expect("agent access switch");
    app.press("role:button[Done]").expect("complete setup");
    app.press_key("f7").expect("onboarded snapshot");
    app.wait_for("Android Emulators")
        .expect("wizard returns to device list");
    verify(&mut app);
}

#[test]
fn an_older_host_reaches_the_retryable_availability_error() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::OldHost);
    app.wait_for("The environment request failed.")
        .expect("unsupported stream error");
    app.wait_for("role:button[Retry]").expect("explicit retry");
    assert!(!app.screen().shows("Set up devices"));
    assert!(
        !app.screen()
            .matches("role:button[Refresh devices]")
            .expect("refresh selector")
    );
    verify(&mut app);
}

fn late_open(scenario: Scenario) {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(scenario);
    app.wait_for("role:button[Start Pixel]")
        .expect("device list");
    app.press("role:button[Start Pixel]").expect("open device");
    app.wait_for("Starting device…").expect("pending mutation");
    app.press_key("f6")
        .expect("replace the selection or session");
    app.wait_for("Finding devices…")
        .expect("old frame is hidden");
    if scenario == Scenario::ReplaceSession {
        app.wait_for("Connection lost. The change may not have applied.")
            .expect("an in-flight open has ambiguous delivery");
    } else {
        app.press_key("f8").expect("receive old reply");
    }
    verify(&mut app);
}

#[test]
fn a_late_open_cannot_activate_a_device_after_switching_threads() {
    late_open(Scenario::SwitchThread);
}

#[test]
fn replacing_a_session_during_open_reports_unknown_delivery() {
    late_open(Scenario::ReplaceSession);
}

#[test]
fn escape_dismisses_device_setup() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    app.press_key("Escape")
        .expect("dismiss setup from the keyboard");
    app.wait_for_gone("Set up devices", std::time::Duration::from_secs(3))
        .expect("device setup dismissed");
    app.wait_for("id:panel-surface-launcher")
        .expect("launcher remains open");
    assert!(
        !app.screen()
            .matches("role:switch[Enable device hub]")
            .expect("switch selector")
    );
}

#[test]
fn failed_host_retry_only_appears_when_the_server_advertises_it() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::RetryHost);
    app.wait_for("Remote host refused startup")
        .expect("host status detail");
    assert!(
        !app.screen()
            .matches("role:button[Retry]")
            .expect("retry selector")
    );
    app.press_key("f8").expect("server announces retry support");
    app.wait_for("role:button[Retry]")
        .expect("host retry becomes available");
    app.press("role:button[Retry]")
        .expect("retry the failed host");
    verify(&mut app);
}

#[test]
fn dismissing_setup_with_cancel_leaves_the_launcher_open() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    app.press("role:button[Cancel]").expect("cancel setup");
    app.wait_for("id:panel-surface-launcher")
        .expect("launcher remains open");
}

#[test]
fn a_clean_eof_before_the_first_snapshot_offers_a_working_retry() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::EmptyStream);
    app.wait_for("The environment request failed.")
        .expect("a completed stream without data is unavailable");
    app.press("role:button[Retry]").expect("subscribe again");
    app.wait_for("Android Emulators")
        .expect("snapshot from the new subscription");
}

#[test]
fn a_restricted_session_has_no_stream_retry_control() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Restricted);
    app.wait_for("The environment request failed.")
        .expect("read access required");
    assert!(
        !app.screen()
            .matches("role:button[Retry]")
            .expect("retry selector")
    );
    verify(&mut app);
}

fn refuses_press(app: &mut Headless, selector: &str) {
    app.wait_for(selector).expect("operation is visible");
    let error = app
        .press(selector)
        .expect_err("read-only control refuses input");
    assert!(error.contains("disabled"), "{selector}: {error}");
}

#[test]
fn a_read_only_device_list_disables_host_retry_open_and_shutdown() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::ReadOnly);
    app.wait_for("Local device hub offline")
        .expect("failed host status");
    refuses_press(&mut app, "role:button[Retry]");
    refuses_press(&mut app, "role:button[Start Pixel]");
    refuses_press(&mut app, "role:button[Power off iPhone]");
}

#[test]
fn a_read_only_open_tab_disables_power_off() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::ReadOnlyActive);
    app.wait_for("Device is open.").expect("active device");
    refuses_press(&mut app, "role:button[Power off device]");
}

#[test]
fn a_late_power_off_does_not_dismiss_a_tab_after_switching_threads() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::CloseAfterSwitch);
    app.wait_for("Device is open.").expect("active device");
    app.press("role:button[Power off device]")
        .expect("power off the device");
    app.press_key("f6")
        .expect("switch threads with a pending close");
    app.wait_for("Finding devices…").expect("old thread hidden");
    app.press_key("f8").expect("deliver close response");
    verify(&mut app);
}
