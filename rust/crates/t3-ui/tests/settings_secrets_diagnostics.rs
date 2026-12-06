#![cfg(not(target_arch = "wasm32"))]

use std::{
    rc::Rc,
    sync::{
        Once,
        atomic::{AtomicBool, Ordering},
    },
};

use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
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
    diagnostics: bool,
    writable: bool,
    resolves: bool,
    maintain: bool,
    unsupported_host: bool,
    /// Stream a live snapshot without granting maintenance.
    stream: bool,
    otlp: bool,
    /// Put the executable under a directory whose name contains a space.
    spaced_path: bool,
    /// Hold this method's first reply until the connection is dropped; empty holds none.
    hold: String,
    /// A host that advertises neither check.
    no_checks: bool,
    /// Both checks fail with a typed error carrying text that must not be shown.
    check_errors: bool,
    /// Serve the configuration from a stream that `ctrl+shift+p` and `ctrl+shift+x` update.
    live_config: bool,
    /// Stream a snapshot whose native monitor is degraded.
    degraded: bool,
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let page = if props.diagnostics {
        SettingsPage::Diagnostics
    } else {
        SettingsPage::Secrets
    };
    provide_context(Navigator::new(Route::Settings(page)));
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let server = FakeEnvironment::new("machine", spawner.clone());
    server.set_shell(t3_client::testing::environment::shell(&[]));
    let mut grants = vec!["orchestration:read", "diagnostics:read"];
    if props.writable {
        grants.extend(["settings:write", "providers:manage"]);
    }
    if props.maintain {
        grants.push("environment:maintain");
    }
    server.set_permissions(&grants);
    let otlp = props.otlp;
    let (no_checks, check_errors, live_config) =
        (props.no_checks, props.check_errors, props.live_config);
    let mut configured = serde_json::Value::Null;
    server.edit_config(|config| {
        if otlp {
            config["settings"]["observability"]["otlpTracesUrl"] = json!(OTLP_URL);
            config["environment"]["capabilities"]["otlpEndpointCheck"] = json!(true);
        }
        config["environment"]["platform"]["os"] = json!(if props.unsupported_host { "unknown" } else { "linux" });
        config["secretProviderSettings"] = json!(true);
        config["secretReferences"] = json!(true);
        config["environment"]["capabilities"]["secretSourceCheck"] = json!(true);
        config["settings"]["secretProviders"] =
            json!({"personal":{"kind":"one_password","label":"Personal","config":{"account":"private-account.1password.com"}}});
        if no_checks {
            config["environment"]["capabilities"]["secretSourceCheck"] = json!(false);
            config["environment"]["capabilities"]["otlpEndpointCheck"] = json!(false);
        }
        // One editable endpoint row, so its buttons are unambiguous.
        config["observability"]["otlpMetricsSource"] = json!("environment");
        config["observability"]["otlpLogsSource"] = json!("environment");
        configured = config.clone();
    });
    let held = Rc::new((!props.hold.is_empty()).then(|| server.defer_reply(&props.hold)));
    let updates = live_config.then(|| {
        let updates = server.stream_updates("subscribeServerConfig");
        updates
            .unbounded_send(json!({"version":1,"type":"snapshot","config":configured}))
            .expect("queue the snapshot");
        updates
    });
    // After any held reply, which the first write takes.
    server.reply("server.updateSettings", Ok(configured["settings"].clone()));
    server.register("server.checkOtlpEndpoint", CallKind::Unary);
    server.register("server.checkSecretSource", CallKind::Unary);
    if check_errors {
        // A shape both methods declare, so the client keeps its message.
        let error = json!({"_tag":"EnvironmentAuthorizationError",
            "message":"must-never-echo-fixture-secret","requiredScope":"orchestration:read"});
        server.reply("server.checkSecretSource", Err(error.clone()));
        server.reply("server.checkOtlpEndpoint", Err(error));
    } else {
        server.reply(
            "server.checkOtlpEndpoint",
            Ok(json!({"_tag":"Accepted","latencyMs":3})),
        );
    }
    server.reply(
        "server.checkSecretSource",
        Ok(if props.resolves {
            json!({"_tag":"Resolved"})
        } else {
            json!({"_tag":"Failed","detail":"must-never-echo-fixture-secret"})
        }),
    );
    server.register("subscribeResourceTelemetry", CallKind::Stream);
    if props.maintain || props.stream {
        let mut sample = snapshot();
        if props.spaced_path {
            sample["processes"][0]["command"] = json!(SPACED_COMMAND);
        }
        if props.degraded {
            sample["health"]["native"]["status"] = json!("degraded");
        }
        server.stream_snapshot("subscribeResourceTelemetry", vec![sample]);
    }
    server.register("server.retryResourceTelemetry", CallKind::Unary);
    server.reply(
        "server.retryResourceTelemetry",
        Ok(json!({"accepted":true,"snapshot":snapshot()})),
    );
    server.register("server.signalProcess", CallKind::Unary);
    server.reply(
        "server.signalProcess",
        Ok(json!({
            "pid":2,"signal":"SIGINT","signaled":true,"message":{"_tag":"None"}
        })),
    );
    server.register("server.getProcessDiagnostics", CallKind::Unary);
    server.reply(
        "server.getProcessDiagnostics",
        Ok(json!({
            "serverPid":1,"readAt":"2026-11-29T00:00:00Z","processCount":1,"totalRssBytes":1024,
            "totalCpuPercent":5,"processes":[{
                "pid":2,"startTimeMs":42,"ppid":1,"pgid":{"_tag":"None"},"status":"R",
                "cpuPercent":5,"rssBytes":1024,"elapsed":"00:01","depth":1,"childPids":[],
                "command": if props.spaced_path {
                    SPACED_COMMAND
                } else {
                    "agent /home/private-user/project --token seeded-token Authorization: Bearer seeded-header"
                }
            }],"error":{"_tag":"None"}
        })),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let paired = signal(false);
    let pairing = server.pairing();
    let connecting = client.clone();
    spawner(
        async move {
            connecting.pair(pairing).await.expect("pair fake");
            paired.set(true);
        }
        .boxed_local(),
    );
    let reconnected = signal(false);
    let nothing_sent = signal(false);
    let dropped = server.clone();
    on_key("ctrl+shift+d", move |_| {
        // The held reply is never sent: the connection goes first.
        let _held = &held;
        dropped.disconnect_sockets();
    });
    let reconnecting = client.clone();
    let reconnect_spawner = spawner.clone();
    on_key("ctrl+shift+r", move |_| {
        let client = reconnecting.clone();
        reconnect_spawner(
            async move {
                client
                    .reconnect(&t3_client::types::EnvironmentId("machine".into()))
                    .await
                    .expect("reconnect");
                reconnected.set(true);
            }
            .boxed_local(),
        );
    });
    let wire = server.clone();
    on_key("ctrl+shift+w", move |_| {
        nothing_sent.set(
            ["server.updateSettings", "server.signalProcess"]
                .iter()
                .all(|method| wire.calls(method).is_empty()),
        );
    });
    let written = signal(String::new());
    let writes = server.clone();
    on_key("ctrl+shift+m", move |_| {
        written.set(format!(
            "Writes {}",
            json!(writes.calls("server.updateSettings"))
        ));
    });
    let asked = server.clone();
    let endpoint_checked = signal(false);
    on_key("ctrl+shift+e", move |_| {
        endpoint_checked.set(
            asked.calls("server.checkOtlpEndpoint")
                == vec![json!({"signal":"traces","url":TYPED_URL})],
        );
    });
    let rebuilt = updates.clone();
    // Same session; what changed here rebuilds the settings pages.
    let mut replaced = configured.clone();
    replaced["environment"]["platform"]["os"] = json!("windows");
    replaced["environment"]["capabilities"]["secretSourceCheck"] = json!(false);
    on_key("ctrl+shift+x", move |_| {
        if let Some(updates) = &rebuilt {
            updates
                .unbounded_send(json!({"version":1,"type":"snapshot","config":replaced}))
                .expect("push the replaced configuration");
        }
    });
    on_key("ctrl+shift+p", move |_| {
        if let Some(updates) = &updates {
            let mut settings = configured["settings"].clone();
            settings["observability"]["otlpTracesUrl"] = json!(TYPED_URL);
            updates
                .unbounded_send(
                    json!({"version":1,"type":"settingsUpdated","payload":{"settings":settings}}),
                )
                .expect("push the saved settings");
        }
    });
    let requested = signal(false);
    let signaled = signal(false);
    let process = server.clone();
    on_key("ctrl+shift+i", move |_| {
        signaled.set(
            process.calls("server.signalProcess")
                == vec![json!({
                    "pid":2,"startTimeMs":42,"signal":"SIGINT"
                })],
        );
    });
    let untouched = signal(false);
    let killed = signal(false);
    let quiet = server.clone();
    on_key("ctrl+shift+n", move |_| {
        untouched.set(quiet.calls("server.signalProcess").is_empty());
    });
    let kills = server.clone();
    on_key("ctrl+shift+k", move |_| {
        killed.set(
            kills.calls("server.signalProcess")
                == vec![json!({"pid":2,"startTimeMs":42,"signal":"SIGKILL"})],
        );
    });
    on_key("ctrl+shift+u", move |_| {
        requested.set(
            server.calls("server.checkSecretSource")
                == vec![
                    json!({"source":{"provider":"personal","reference":"op://vault/item/field"}}),
                ],
        );
    });
    let page_view = view()
        .flex_1()
        .child(text(move || written.get()))
        .child(text(
            move || {
                if reconnected.get() { "Reconnected" } else { "" }
            },
        ))
        .child(text(move || {
            if nothing_sent.get() {
                "Nothing sent"
            } else {
                ""
            }
        }))
        .child(text(move || {
            if endpoint_checked.get() {
                "Endpoint checked"
            } else {
                ""
            }
        }))
        .child(text(move || {
            if signaled.get() {
                "Process interrupted"
            } else {
                ""
            }
        }))
        .child(text(
            move || if paired.get() { "Paired fixture" } else { "" },
        ))
        .child(text(move || {
            if requested.get() {
                "Reference checked"
            } else {
                ""
            }
        }))
        .child(text(move || {
            if untouched.get() {
                "Nothing signaled"
            } else {
                ""
            }
        }))
        .child(text(move || if killed.get() { "Kill sent" } else { "" }))
        .child(when(
            move || paired.get(),
            move || untracked(|| shell::screen_for(page, &client)),
        ))
        // After the page, so the dialog is on top and receives the presses.
        .child(t3_ui::ui::confirm::confirm_dialog_host());
    t3_ui::ui::toast::toast_provider(page_view, t3_ui::ui::toast::Position::BottomRight)
}

fn start(page: SettingsPage, writable: bool) -> Headless {
    start_fixture(FixtureProps {
        diagnostics: page == SettingsPage::Diagnostics,
        writable,
        resolves: false,
        maintain: false,
        unsupported_host: false,
        stream: false,
        otlp: false,
        spaced_path: false,
        hold: String::new(),
        no_checks: false,
        check_errors: false,
        live_config: false,
        degraded: false,
    })
}

fn start_fixture(props: FixtureProps) -> Headless {
    static START: Once = Once::new();
    START.call_once(|| {
        log::set_logger(&LOGS).expect("install fixture logger");
        log::set_max_level(log::LevelFilter::Trace);
    });
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(1280.), px(960.)),
        ..EngineConfig::new(Root::new::<Fixture>(move || props.clone()))
    })
    .expect("mount fake settings route");
    app.wait_for("Paired fixture").expect("paired");
    app
}

#[test]
fn accounts_start_masked_and_can_be_revealed_and_hidden() {
    let mut app = start(SettingsPage::Secrets, false);
    app.wait_for("Personal").expect("configured provider");
    assert!(!app.screen().shows("private-account.1password.com"));
    assert!(!app.screen().shows("Add provider"));
    let toggle = "role:button[Toggle account visibility]";
    app.press(toggle).expect("reveal account");
    app.wait_for("private-account.1password.com")
        .expect("account revealed");
    app.press(toggle).expect("hide account");
    assert!(!app.screen().shows("private-account.1password.com"));
}

#[test]
fn verification_calls_the_selected_environment_and_never_echoes_errors() {
    let mut app = start(SettingsPage::Secrets, true);
    app.press("role:button[Verify reference]")
        .expect("open verification");
    app.type_text("label:Secret reference", "op://vault/item/field")
        .expect("enter reference");
    app.press("role:button[Check secret]")
        .expect("check reference");
    app.wait_for("Could not resolve the secret.")
        .expect("generic failure");
    assert!(
        !app.screen()
            .texts()
            .iter()
            .any(|text| text.contains("must-never-echo-fixture-secret"))
    );
    assert!(!LOGS.0.load(Ordering::Relaxed));
    app.press_key("ctrl+shift+u").expect("inspect fake wire");
    app.wait_for("Reference checked")
        .expect("one exact reference check");
}

#[test]
fn process_diagnostics_hide_sensitive_text() {
    let mut app = start(SettingsPage::Diagnostics, false);
    app.wait_for("agent · PID 2").expect("observed process");
    app.press("role:button[Copy diagnostics]")
        .expect("copy report");
    let screen = app.screen();
    let report = screen.clipboard().expect("diagnostics copied");
    assert!(report.contains("\"rssBytes\": 1024"));
    for private in [
        "/home/private-user/project",
        "seeded-token",
        "seeded-header",
        "Authorization",
    ] {
        assert!(!report.contains(private));
        assert!(!screen.texts().iter().any(|text| text.contains(private)));
    }
    assert!(!LOGS.0.load(Ordering::Relaxed));
}

struct LogProbe(AtomicBool);
static LOGS: LogProbe = LogProbe(AtomicBool::new(false));

impl log::Log for LogProbe {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let engine_panic = record.level() == log::Level::Error
            && record.target() == "js"
            && std::env::var_os("T3_UI_ENGINE_PANICS").is_some_and(|mode| mode == "fail");
        if engine_panic && !std::thread::panicking() {
            panic!("the headless engine caught a panic");
        }
        let line = record.args().to_string();
        if [
            "must-never-echo-fixture-secret",
            "seeded-token",
            "seeded-header",
        ]
        .iter()
        .any(|seed| line.contains(seed))
        {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn flush(&self) {}
}

fn snapshot() -> serde_json::Value {
    let time = "2026-11-29T00:00:00Z";
    let none = json!({"_tag":"None"});
    let health =
        json!({"status":"healthy","lastSampleAt":{"_tag":"Some","value":time},"lastError":none});
    let totals = json!({
        "processCount":1,"currentCpuPercent":5,"cpuTimeMs":8,"currentRssBytes":1024,
        "peakRssBytes":1024,"ioReadBytes":0,"ioWriteBytes":0,"ioReadBytesPerSecond":0,
        "ioWriteBytesPerSecond":0,"processStarts":1,"processExits":0
    });
    json!({
        "readAt":time,"sampleIntervalMs":1000,
        "processes":[{
            "identity":{"pid":2,"startTimeMs":42},"ppid":1,"childPids":[],"depth":1,
            "name":"agent","command":"agent /home/private-user/project --token seeded-token",
            "status":"R","category":"provider-root","cpuPercent":5,"cpuTimeMs":8,"residentBytes":1024,
            "peakResidentBytes":1024,"virtualBytes":2048,"ioReadBytes":0,"ioWriteBytes":0,
            "ioReadBytesPerSecond":0,"ioWriteBytesPerSecond":0,"ioSemantics":"unavailable",
            "runTimeMs":1000,"firstSeenAt":time,"lastSeenAt":time
        }],
        "groups":{"backend":totals,"electron":totals,"monitor":totals,"allT3":totals},
        "power":{"source":"unknown","idle":"unknown","idleSeconds":null,"locked":"unknown",
            "suspended":false,"onBattery":"unknown","lowPowerMode":"unknown","thermalState":"unknown",
            "stale":true,"updatedAt":time},
        "speedLimitPercent":none,"attribution":{"readAt":time,"entries":[]},
        "health":{"native":health,"desktop":health,"sidecarVersion":none,"sidecarPid":none,
            "restartCount":0,"collectionDurationMicros":1,"scannedProcessCount":2,"retainedProcessCount":1,
            "inaccessibleProcessCount":0}
    })
}

#[test]
fn a_resolved_reference_reports_success() {
    let mut app = start_fixture(FixtureProps {
        diagnostics: false,
        writable: true,
        resolves: true,
        maintain: false,
        unsupported_host: false,
        stream: false,
        otlp: false,
        spaced_path: false,
        hold: String::new(),
        no_checks: false,
        check_errors: false,
        live_config: false,
        degraded: false,
    });
    app.press("role:button[Verify reference]")
        .expect("open verification");
    app.type_text("label:Secret reference", "op://vault/item/field")
        .expect("enter reference");
    app.press("role:button[Check secret]")
        .expect("check reference");
    app.wait_for("Secret resolved.").expect("resolved");
}

#[test]
fn controls_follow_the_environment_and_send_the_sampled_process_identity() {
    for unsupported_host in [false, true] {
        let mut app = start_fixture(FixtureProps {
            diagnostics: true,
            writable: false,
            resolves: false,
            maintain: true,
            unsupported_host,
            stream: false,
            otlp: false,
            spaced_path: false,
            hold: String::new(),
            no_checks: false,
            check_errors: false,
            live_config: false,
            degraded: false,
        });
        app.wait_for("T3 processes").expect("live sample");
        if unsupported_host {
            assert!(!app.screen().shows("Send SIGINT"));
            assert!(!app.screen().shows("Send SIGKILL"));
        } else {
            app.press("role:button[Send SIGINT]")
                .expect("interrupt descendant");
            app.wait_for("Process signal sent.").expect("result");
            app.press_key("ctrl+shift+i").expect("inspect fake wire");
            app.wait_for("Process interrupted").expect("identity sent");
        }
    }
}

const OTLP_URL: &str =
    "https://user:otlp-seeded-secret@collector.example.com/v1/traces?api_key=otlp-seeded-key";
const SPACED_COMMAND: &str = "/Users/Jane Doe/bin/agent --token seeded-token";

fn diagnostics_props(writable: bool, maintain: bool, stream: bool, otlp: bool) -> FixtureProps {
    FixtureProps {
        diagnostics: true,
        writable,
        resolves: false,
        maintain,
        unsupported_host: false,
        stream,
        otlp,
        spaced_path: false,
        hold: String::new(),
        no_checks: false,
        check_errors: false,
        live_config: false,
        degraded: false,
    }
}

#[test]
fn kill_requires_confirmation_and_cancel_sends_nothing() {
    let mut app = start_fixture(diagnostics_props(false, true, false, false));
    app.wait_for("T3 processes").expect("live sample");
    app.press("role:button[Send SIGKILL]").expect("kill");
    app.wait_for("Send SIGKILL to process 2?")
        .expect("confirm shown");
    app.press("role:button[Cancel]").expect("cancel");
    app.press_key("ctrl+shift+n").expect("inspect");
    app.wait_for("Nothing signaled")
        .expect("cancel sends nothing");
    app.press("role:button[Send SIGKILL]").expect("kill again");
    app.press("role:button[Confirm]").expect("confirm");
    app.wait_for("Process signal sent.").expect("result");
    app.press_key("ctrl+shift+k").expect("inspect");
    app.wait_for("Kill sent").expect("kill identity sent");
}

#[test]
fn no_signal_controls_without_maintain_even_with_live_rows() {
    let mut app = start_fixture(diagnostics_props(false, false, true, false));
    app.wait_for("T3 processes").expect("live sample");
    app.wait_for("agent · PID 2").expect("live row");
    assert!(!app.screen().shows("Send SIGINT"));
    assert!(!app.screen().shows("Send SIGKILL"));
}

#[test]
fn configured_otlp_endpoint_is_never_rendered() {
    for writable in [false, true] {
        let mut app = start_fixture(diagnostics_props(writable, false, false, true));
        app.wait_for("OpenTelemetry export").expect("section");
        app.press("role:button[Environment scope: All environments]")
            .expect("scope menu");
        app.press("role:menuitemradio[Fake host]")
            .expect("pick environment");
        app.wait_for("Traces endpoint").expect("export section");
        let screen = app.screen();
        for private in [
            "otlp-seeded-secret",
            "otlp-seeded-key",
            "collector.example.com",
        ] {
            assert!(!screen.texts().iter().any(|t| t.contains(private)));
        }
        if writable {
            // Input values are not part of `texts()`, so read the field itself.
            assert_eq!(
                screen
                    .input_text("label:Traces endpoint")
                    .expect("one field"),
                Some("")
            );
            assert!(
                screen
                    .matches("text:Configured endpoint")
                    .expect("selector")
            );
        } else {
            assert!(screen.shows("Configured"));
        }
        app.press("role:button[Copy diagnostics]").expect("copy");
        assert!(
            !app.screen()
                .clipboard()
                .unwrap_or_default()
                .contains("otlp-seeded")
        );
    }
}

#[test]
fn process_names_come_from_the_executable_not_a_cut_command_line() {
    for (stream, row) in [(true, "agent · PID 2"), (false, "Process · PID 2")] {
        let mut app = start_fixture(FixtureProps {
            spaced_path: true,
            ..diagnostics_props(false, false, stream, false)
        });
        if stream {
            app.wait_for("T3 processes").expect("live sample");
        }
        app.wait_for(row).expect("process row");
        let screen = app.screen();
        for private in ["Jane", "Doe", "seeded-token"] {
            assert!(!screen.texts().iter().any(|text| text.contains(private)));
        }
    }
}

const TYPED_URL: &str = "http://localhost:4318/v1/traces";
const LOST: &str = "Connection lost. The change may not have applied.";
const REPLACED: &str = "Connection or selection changed. Review and try again.";

fn holding(props: FixtureProps, method: &str) -> Headless {
    start_fixture(FixtureProps {
        hold: method.into(),
        ..props
    })
}

fn secrets_props() -> FixtureProps {
    FixtureProps {
        diagnostics: false,
        ..diagnostics_props(true, false, false, false)
    }
}

fn open_export_form(app: &mut Headless) {
    app.wait_for("OpenTelemetry export").expect("section");
    app.press("role:button[Environment scope: All environments]")
        .expect("scope menu");
    app.press("role:menuitemradio[Fake host]")
        .expect("pick environment");
    app.wait_for("Traces endpoint").expect("export section");
}

fn drop_connection(app: &mut Headless) {
    app.settle();
    app.press_key("ctrl+shift+d").expect("drop the connection");
}

fn reconnect(app: &mut Headless) {
    app.press_key("ctrl+shift+r").expect("reconnect");
    app.wait_for("Reconnected").expect("replacement session");
}

#[test]
fn a_lost_provider_removal_says_it_may_not_have_applied() {
    let mut app = holding(secrets_props(), "server.updateSettings");
    app.press("role:button[Remove]").expect("remove");
    app.press("role:button[Confirm]").expect("confirm");
    drop_connection(&mut app);
    app.wait_for(LOST).expect("lost reply");
}

#[test]
fn a_removal_confirmed_after_a_reconnect_sends_nothing() {
    let mut app = start_fixture(secrets_props());
    app.press("role:button[Remove]").expect("remove");
    app.wait_for("role:button[Confirm]").expect("confirmation");
    reconnect(&mut app);
    app.press("role:button[Confirm]").expect("confirm");
    app.wait_for(REPLACED).expect("refused");
    app.press_key("ctrl+shift+w").expect("inspect fake wire");
    app.wait_for("Nothing sent").expect("no write");
}

#[test]
fn a_kill_confirmed_after_a_reconnect_signals_nothing() {
    let mut app = start_fixture(diagnostics_props(false, true, false, false));
    app.wait_for("T3 processes").expect("live sample");
    app.press("role:button[Send SIGKILL]").expect("kill");
    app.wait_for("role:button[Confirm]").expect("confirmation");
    reconnect(&mut app);
    app.press("role:button[Confirm]").expect("confirm");
    app.wait_for(REPLACED).expect("refused");
    app.press_key("ctrl+shift+w").expect("inspect fake wire");
    app.wait_for("Nothing sent").expect("no signal");
}

#[test]
fn a_confirmation_left_over_a_rebuilt_page_sends_nothing() {
    let mut app = start_fixture(FixtureProps {
        live_config: true,
        ..secrets_props()
    });
    app.wait_for("role:button[Verify reference]")
        .expect("the first page");
    app.press("role:button[Remove]").expect("remove");
    app.wait_for("role:button[Confirm]").expect("confirmation");
    app.press_key("ctrl+shift+x")
        .expect("replace the configuration");
    app.settle();
    assert!(!app.screen().shows("Verify reference"), "rebuilt");
    app.press("role:button[Confirm]").expect("confirm");
    app.wait_for(REPLACED).expect("refused");
    app.press_key("ctrl+shift+w").expect("inspect fake wire");
    app.wait_for("Nothing sent").expect("no write");

    let mut app = start_fixture(FixtureProps {
        live_config: true,
        ..diagnostics_props(false, true, false, false)
    });
    app.wait_for("role:button[Send SIGINT]")
        .expect("the first panel");
    app.press("role:button[Send SIGKILL]").expect("kill");
    app.wait_for("role:button[Confirm]").expect("confirmation");
    app.press_key("ctrl+shift+x")
        .expect("replace the configuration");
    app.settle();
    assert!(!app.screen().shows("Send SIGINT"), "rebuilt");
    app.press("role:button[Confirm]").expect("confirm");
    app.wait_for(REPLACED).expect("refused");
    app.press_key("ctrl+shift+w").expect("inspect fake wire");
    app.wait_for("Nothing sent").expect("no signal");
}

#[test]
fn a_lost_signal_reply_says_it_may_not_have_applied() {
    let mut app = holding(
        diagnostics_props(false, true, false, false),
        "server.signalProcess",
    );
    app.wait_for("T3 processes").expect("live sample");
    app.press("role:button[Send SIGINT]").expect("interrupt");
    drop_connection(&mut app);
    app.wait_for(LOST).expect("lost reply");
}

#[test]
fn a_lost_export_save_says_it_may_not_have_applied() {
    let mut app = holding(
        diagnostics_props(true, false, false, false),
        "server.updateSettings",
    );
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter endpoint");
    app.press("role:button[Save export settings]")
        .expect("save");
    drop_connection(&mut app);
    app.wait_for(LOST).expect("lost reply");
}

#[test]
fn saving_export_settings_reports_success() {
    let mut app = start_fixture(diagnostics_props(true, false, false, false));
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter endpoint");
    app.press("role:button[Save export settings]")
        .expect("save");
    app.wait_for("Saved. Restart the server to apply.")
        .expect("saved");
}

#[test]
fn the_saved_notice_outlives_the_form_the_new_configuration_rebuilds() {
    let mut app = start_fixture(FixtureProps {
        live_config: true,
        ..diagnostics_props(true, false, false, false)
    });
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter endpoint");
    app.press("role:button[Save export settings]")
        .expect("save");
    app.wait_for("Saved. Restart the server to apply.")
        .expect("saved");
    app.press_key("ctrl+shift+p")
        .expect("push the new settings");
    app.wait_for("role:button[Clear endpoint]")
        .expect("the rebuilt form");
    app.settle();
    assert!(app.screen().shows("Saved. Restart the server to apply."));
}

#[test]
fn the_endpoint_check_sends_the_typed_url_and_reports_acceptance() {
    let mut app = start_fixture(diagnostics_props(true, false, false, true));
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter endpoint");
    app.press("role:button[Check endpoint]").expect("check");
    app.wait_for("Connected.").expect("accepted");
    app.press_key("ctrl+shift+e").expect("inspect fake wire");
    app.wait_for("Endpoint checked").expect("one exact check");
}

#[test]
fn check_errors_are_worded_by_the_client() {
    let mut app = start_fixture(FixtureProps {
        check_errors: true,
        ..secrets_props()
    });
    app.press("role:button[Verify reference]")
        .expect("open verification");
    app.type_text("label:Secret reference", "op://vault/item/field")
        .expect("enter reference");
    app.press("role:button[Check secret]")
        .expect("check reference");
    app.wait_for("Could not reach the server.")
        .expect("secret check error");
    let echoed = |app: &Headless| {
        app.screen()
            .texts()
            .iter()
            .any(|text| text.contains("must-never-echo-fixture-secret"))
    };
    assert!(!echoed(&app));

    let mut app = start_fixture(FixtureProps {
        check_errors: true,
        ..diagnostics_props(true, false, false, true)
    });
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter endpoint");
    app.press("role:button[Check endpoint]").expect("check");
    app.wait_for("Could not check the endpoint.")
        .expect("endpoint check error");
    assert!(!echoed(&app));
    assert!(!LOGS.0.load(Ordering::Relaxed));
}

#[test]
fn a_host_without_the_checks_offers_neither() {
    let mut app = start_fixture(FixtureProps {
        no_checks: true,
        ..secrets_props()
    });
    app.wait_for("role:button[Add provider]")
        .expect("providers stay manageable");
    assert!(!app.screen().shows("Verify reference"));

    let mut app = start_fixture(FixtureProps {
        no_checks: true,
        ..diagnostics_props(true, false, false, true)
    });
    open_export_form(&mut app);
    assert!(!app.screen().shows("Check endpoint"));
}

/// The `server.updateSettings` payloads the environment has received.
fn writes(app: &mut Headless) -> Vec<serde_json::Value> {
    app.settle();
    app.press_key("ctrl+shift+m").expect("inspect fake wire");
    app.settle();
    let line = app
        .screen()
        .texts()
        .into_iter()
        .find_map(|text| text.strip_prefix("Writes ").map(str::to_owned))
        .expect("the recorded writes");
    serde_json::from_str(&line).expect("payloads")
}

#[test]
fn adding_a_provider_validates_then_sends_it() {
    let mut app = start_fixture(secrets_props());
    app.press("role:button[Add provider]").expect("open");
    app.wait_for("Add a 1Password provider").expect("dialog");
    // The trigger keeps its name; the dialog's own button matches first.
    let submit = "role:dialog >> role:button[Add provider] >> nth=0";
    app.press(submit).expect("submit empty");
    app.wait_for("Enter a name.\nEnter the 1Password account.")
        .expect("both issues");
    assert!(writes(&mut app).is_empty());
    app.type_text("label:Name", "Team Vault").expect("name");
    app.type_text("label:Account", "team.1password.com")
        .expect("account");
    app.press(submit).expect("submit");
    let sent = writes(&mut app);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0]["patch"]["secretProviders"],
        json!({"team-vault":{"kind":"one_password","label":"Team Vault",
            "config":{"account":"team.1password.com"}}})
    );
}

#[test]
fn editing_a_provider_sends_it_under_its_own_id() {
    let mut app = start_fixture(secrets_props());
    app.press("role:button[Edit]").expect("open");
    app.wait_for("Edit Personal").expect("dialog");
    app.type_text("label:Name", " team").expect("rename");
    app.press("role:button[Save changes]").expect("save");
    let sent = writes(&mut app);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(
        sent[0]["patch"]["secretProviders"],
        json!({"personal":{"kind":"one_password","label":"Personal team",
            "config":{"account":"private-account.1password.com"}}})
    );
}

fn degraded_props(maintain: bool) -> FixtureProps {
    FixtureProps {
        degraded: true,
        ..diagnostics_props(false, maintain, true, false)
    }
}

const RETRY: &str = "role:button[Retry resource monitor]";

#[test]
fn a_degraded_monitor_offers_a_retry_only_with_maintain() {
    let mut app = start_fixture(degraded_props(false));
    app.wait_for("agent · PID 2").expect("live sample");
    assert!(!app.screen().matches(RETRY).expect("selector"));

    let mut app = start_fixture(degraded_props(true));
    app.wait_for(RETRY).expect("offered");
    app.press(RETRY).expect("retry");
    // The reply carries a healthy snapshot.
    app.settle();
    assert!(!app.screen().matches(RETRY).expect("selector"));
}

#[test]
fn a_lost_monitor_retry_says_it_may_not_have_applied() {
    let mut app = holding(degraded_props(true), "server.retryResourceTelemetry");
    app.wait_for(RETRY).expect("offered");
    app.press(RETRY).expect("retry");
    drop_connection(&mut app);
    app.wait_for(LOST).expect("lost reply");
}

/// Until the new configuration rebuilds the form, the form itself holds what was saved.
#[test]
fn a_saved_endpoint_is_remembered_trimmed() {
    let mut app = start_fixture(diagnostics_props(true, false, false, false));
    open_export_form(&mut app);
    app.type_text("label:Traces endpoint", &format!("  {TYPED_URL}  "))
        .expect("enter endpoint");
    app.press("role:button[Save export settings]")
        .expect("save");
    app.wait_for("Saved. Restart the server to apply.")
        .expect("saved");
    let sent = writes(&mut app);
    assert_eq!(
        sent[0]["patch"]["observability"]["otlpTracesUrl"],
        json!(TYPED_URL)
    );
    // The same address again changes nothing, so there is nothing to save.
    app.type_text("label:Traces endpoint", TYPED_URL)
        .expect("enter the same endpoint");
    app.settle();
    let _ = app.press("role:button[Save export settings]");
    assert_eq!(writes(&mut app).len(), 1);
}
