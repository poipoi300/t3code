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
    server.edit_config(|config| {
        config["environment"]["platform"]["os"] = json!(if props.unsupported_host { "unknown" } else { "linux" });
        config["secretProviderSettings"] = json!(true);
        config["secretReferences"] = json!(true);
        config["environment"]["capabilities"]["secretSourceCheck"] = json!(true);
        config["settings"]["secretProviders"] =
            json!({"personal":{"kind":"one_password","label":"Personal","config":{"account":"private-account.1password.com"}}});
    });
    server.register("server.checkSecretSource", CallKind::Unary);
    server.reply(
        "server.checkSecretSource",
        Ok(if props.resolves {
            json!({"_tag":"Resolved"})
        } else {
            json!({"_tag":"Failed","detail":"must-never-echo-fixture-secret"})
        }),
    );
    server.register("subscribeResourceTelemetry", CallKind::Stream);
    if props.maintain {
        server.stream_snapshot("subscribeResourceTelemetry", vec![snapshot()]);
    }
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
                "command":"agent /home/private-user/project --token seeded-token Authorization: Bearer seeded-header"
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
    on_key("ctrl+shift+u", move |_| {
        requested.set(
            server.calls("server.checkSecretSource")
                == vec![
                    json!({"source":{"provider":"personal","reference":"op://vault/item/field"}}),
                ],
        );
    });
    view()
        .flex_1()
        .child(t3_ui::ui::confirm::confirm_dialog_host())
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
        .child(when(
            move || paired.get(),
            move || untracked(|| shell::screen_for(page, &client)),
        ))
}

fn start(page: SettingsPage, writable: bool) -> Headless {
    start_fixture(FixtureProps {
        diagnostics: page == SettingsPage::Diagnostics,
        writable,
        resolves: false,
        maintain: false,
        unsupported_host: false,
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
fn process_diagnostics_hide_sensitive_text_and_unauthorized_controls() {
    let mut app = start(SettingsPage::Diagnostics, false);
    app.wait_for("agent · PID 2").expect("observed process");
    assert!(
        !app.screen()
            .matches("role:button[Send SIGKILL]")
            .expect("signal selector")
    );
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
