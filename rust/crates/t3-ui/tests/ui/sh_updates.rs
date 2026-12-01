//! Provider updates through the real client and the footer entry.
use crate::support::{DESKTOP, PHONE};
use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{CallKind, environment::FakeEnvironment},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
#[component]
fn UpdateFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let owner = Owner::current();
    let spawn_client: Spawner = Rc::new(move |f| {
        owner.run(|| {
            spawn(f);
        })
    });
    let server = FakeEnvironment::new("machine", spawn_client.clone());
    server.set_permissions(&["orchestration:read", "providers:manage"]);
    let provider = json!({"instanceId":"codex","driver":"codex","enabled":true,"installed":true,"version":"1.0.0","status":"ready","auth":{"status":"authenticated"},"checkedAt":"2026-06-20T00:00:00Z","models":[],"skills":[],"slashCommands":[],"versionAdvisory":{"status":"behind_latest","currentVersion":"1.0.0","latestVersion":"2.0.0","updateCommand":"managed update","canUpdate":true,"checkedAt":null,"message":null}});
    server.edit_config(|c| {
        c["environment"]["serverVersion"] = json!("1.0.0");
        let mut alternate = provider.clone();
        alternate["instanceId"] = json!("codex-another");
        c["providers"] = json!([alternate, provider]);
    });
    server.register("server.refreshProviders", CallKind::Unary);
    server.reply(
        "server.refreshProviders",
        Ok(json!({"providers":[provider.clone()]})),
    );
    server.register("server.updateProvider", CallKind::Unary);
    let mut settled = provider;
    settled["installedVersion"] = json!("2.0.0");
    settled["versionAdvisory"]["status"] = json!("current");
    settled["updateState"] = json!({"status":"succeeded","startedAt":null,"finishedAt":null,"message":"Restart the server","output":null});
    server.reply("server.updateProvider", Ok(json!({"providers":[settled]})));
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn_client.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawn_client(
        async move {
            pairing.await.expect("pair update environment");
        }
        .boxed_local(),
    );
    let received = signal("");
    let store = client.store().clone();
    on_key("ctrl+shift+r", move |_| {
        let snapshot = store.snapshot();
        let (id, env) = snapshot
            .environments
            .first_key_value()
            .expect("paired machine");
        let mut config = env.config.as_deref().expect("machine config").clone();
        config.environment.capabilities.usage_model_aliases =
            Some(config.environment.capabilities.usage_model_aliases != Some(true));
        assert!(store.set_config(id, env.session, config));
        received.set("Config refreshed");
    });
    let inspected = stored(0);
    let wire = server.clone();
    on_key("ctrl+shift+n", move |_| {
        assert!(
            wire.calls("server.updateProvider").is_empty(),
            "installation requires confirmation"
        );
        inspected.replace(inspected.get() + 1);
        received.set(if inspected.get() == 1 {
            "No install before confirmation"
        } else {
            "No install after Cancel"
        });
    });
    on_key("ctrl+shift+i", move |_| {
        assert_eq!(inspected.get(), 2, "both pre-install wire inspections ran");
        assert_eq!(
            server.calls("server.updateProvider"),
            [json!({"provider":"codex","instanceId":"codex"})]
        );
        assert_eq!(
            server.calls("server.refreshProviders"),
            [json!({"refreshModels":true})]
        );
        for blocked in [
            "server.updateServer",
            "server.updateServerWithProgress",
            "server.commitDesktopUpdate",
        ] {
            assert!(server.calls(blocked).is_empty());
        }
        received.set("One provider updated");
    });
    view()
        .flex_1()
        .child(t3_ui::screens::updates::footer_for(&client, Some("1.1.0")))
        .child(text(move || received.get()))
}
fn run(window: (f32, f32)) {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<UpdateFixture>())
    };
    if window == DESKTOP {
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
        config.environment.os = nsh_core::platform::Os::Linux;
    }
    let mut app = Headless::start(config).expect("headless updates");
    app.wait_for("Update all")
        .expect("provider update discovered");
    assert!(app.screen().shows("Fake host · 1.0.0 → 1.1.0"));
    let notice = app
        .screen()
        .id("Fake host · 1.0.0 → 1.1.0")
        .expect("version notice");
    app.press_key("ctrl+shift+r")
        .expect("change unrelated setting");
    app.wait_for("Config refreshed").expect("config delivered");
    assert_eq!(app.screen().id("Fake host · 1.0.0 → 1.1.0"), Ok(notice));
    app.press("role:button[Check for updates]")
        .expect("refresh provider advisories");
    app.press("role:button[Update all]")
        .expect("review updates");
    app.wait_for("Update 1 machine?").expect("confirmation");
    assert!(app.screen().shows("1 provider update"));
    app.press_key("ctrl+shift+n")
        .expect("inspect wire before confirmation");
    assert_eq!(app.screen().count("role:alertdialog"), Ok(1));
    if window == PHONE {
        app.press("role:alertdialog >> role:button[Cancel]")
            .expect("tap Cancel");
    } else {
        app.press_key("enter")
            .expect("activate initially focused Cancel");
    }
    app.wait_for_gone("role:alertdialog", std::time::Duration::from_secs(2))
        .expect("cancel closed confirmation");
    app.press_key("ctrl+shift+n")
        .expect("inspect wire after Cancel");
    app.wait_for("No install after Cancel")
        .expect("both inspections delivered");
    app.press("role:button[Update all]").expect("review again");
    app.press("role:button[Update]").expect("confirm");
    app.wait_for("Provider updated")
        .expect("authoritative result");
    app.wait_for("Fake host · Codex: Restart the server")
        .expect("scoped restart instruction");
    app.press_key("ctrl+shift+i").expect("check wire calls");
    app.wait_for("One provider updated")
        .expect("deduplicated driver");
}
#[test]
fn desktop_confirms_and_updates_provider() {
    run(DESKTOP)
}
#[test]
fn phone_confirms_and_updates_provider() {
    run(PHONE)
}

const MANAGED_UPDATE: &str = "server.updateServerWithProgress";
const LIFECYCLE: &str = "subscribeServerLifecycle";
const RELEASE: &str = "server.getNpmRelease";
const NIGHTLY: &str = "1.1.0-nightly.20261130.1";

#[derive(Clone, Copy, Debug, PartialEq)]
enum ManagedScenario {
    Success,
    Failure,
    PolicyOff,
    NoPermission,
    ReconnectBeforeStart,
    LostReply,
    Track,
    TrackBlocked,
    UnknownDatabase,
    UnknownReleaseDatabase,
    Downgrade,
    RespawnDowngrade,
    StableFromNightly,
    Preview,
    Rollback,
}

#[derive(Clone, PartialEq, Props)]
struct ManagedProps {
    scenario: usize,
}

fn ready(version: &str, restarted: bool, outcome: serde_json::Value) -> serde_json::Value {
    let at = if restarted {
        "2026-11-30T00:00:02Z"
    } else {
        "2026-11-30T00:00:01Z"
    };
    let mut ready = json!({
        "type":"ready", "version":1, "sequence":2,
        "payload":{"at":at,"environment":{"environmentId":"machine","label":"Fake host",
            "platform":{"os":"linux","arch":"x64"},"serverVersion":version,
            "orchestrationProtocolVersion":2,"capabilities":{}}}
    });
    if !outcome.is_null() {
        ready["payload"]["updateOutcome"] = outcome;
    }
    ready
}

#[component]
fn ManagedFixture(props: ManagedProps) -> impl IntoElement {
    use futures::StreamExt;
    use t3_client::{connection::Phase, types::EnvironmentId};
    use t3_ui::{
        runtime::{Rt, host::Choice},
        screens::settings::shell,
        state::nav::{Navigator, Route, SettingsPage},
        ui::toast::{Position, toast_provider},
    };

    let scenario = [
        ManagedScenario::Success,
        ManagedScenario::Failure,
        ManagedScenario::PolicyOff,
        ManagedScenario::NoPermission,
        ManagedScenario::ReconnectBeforeStart,
        ManagedScenario::LostReply,
        ManagedScenario::Track,
        ManagedScenario::TrackBlocked,
        ManagedScenario::UnknownDatabase,
        ManagedScenario::UnknownReleaseDatabase,
        ManagedScenario::Downgrade,
        ManagedScenario::RespawnDowngrade,
        ManagedScenario::StableFromNightly,
        ManagedScenario::Preview,
        ManagedScenario::Rollback,
    ][props.scenario];
    let about = matches!(
        scenario,
        ManagedScenario::Track
            | ManagedScenario::TrackBlocked
            | ManagedScenario::UnknownDatabase
            | ManagedScenario::UnknownReleaseDatabase
            | ManagedScenario::Downgrade
            | ManagedScenario::RespawnDowngrade
            | ManagedScenario::StableFromNightly
            | ManagedScenario::Preview
    );
    let current_version = match scenario {
        ManagedScenario::Downgrade | ManagedScenario::RespawnDowngrade => {
            "1.2.0-nightly.20261201.1"
        }
        ManagedScenario::StableFromNightly => NIGHTLY,
        ManagedScenario::Preview => "1.0.0-preview.20261101.1",
        _ => "1.0.0",
    };
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let server = FakeEnvironment::new("machine", spawner.clone());
    if scenario == ManagedScenario::NoPermission {
        server.set_permissions(&["orchestration:read"]);
    } else {
        server.set_permissions(&["orchestration:read", "environment:maintain"]);
    }
    server.edit_config(|config| {
        config["environment"]["serverVersion"] = json!(current_version);
        if scenario != ManagedScenario::UnknownDatabase {
            config["environment"]["databaseMigration"] = json!(91);
        }
        config["environment"]["capabilities"]["serverSelfUpdate"] = json!(
            if scenario == ManagedScenario::RespawnDowngrade {
                "respawn"
            } else {
                "boot-service"
            }
        );
        config["environment"]["capabilities"]["serverSelfUpdateProgress"] = json!(true);
        config["environment"]["capabilities"]["npmReleaseLookup"] = json!(true);
        if scenario == ManagedScenario::PolicyOff {
            config["managedPolicy"] = json!({"organization":"Acme","lockedSettings":[],"limits":{"updates":{"mode":"off"}}});
        }
    });
    server.register(MANAGED_UPDATE, CallKind::Stream);
    server.register(LIFECYCLE, CallKind::Stream);
    server.register(RELEASE, CallKind::Unary);
    if scenario != ManagedScenario::ReconnectBeforeStart {
        server.set_lifecycle_ready(ready(current_version, false, json!(null)));
    }
    let stable_switch = matches!(
        scenario,
        ManagedScenario::Downgrade
            | ManagedScenario::RespawnDowngrade
            | ManagedScenario::StableFromNightly
    );
    let target = if about && !stable_switch {
        NIGHTLY
    } else {
        "1.1.0"
    };
    let stage = stored(Some(server.stream_results(MANAGED_UPDATE)));
    let release = match scenario {
        ManagedScenario::TrackBlocked => json!({"version":target,"databaseMigration":90}),
        ManagedScenario::UnknownReleaseDatabase => json!({"version":target}),
        _ => json!({"version":target,"databaseMigration":91}),
    };
    for _ in 0..2 {
        server.reply(RELEASE, Ok(release.clone()));
    }
    let platform = server.platform();
    let clock = platform.fake.clone();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let pairing = client.pair(server.pairing());
    spawner(
        async move {
            pairing.await.expect("pair host");
        }
        .boxed_local(),
    );

    let seen = signal("");
    let wire = server.clone();
    on_key("ctrl+shift+u", move |_| {
        let calls = wire.calls(MANAGED_UPDATE);
        assert_eq!(
            calls,
            [if about {
                json!({"targetVersion":NIGHTLY,"channel":"nightly","targetDatabaseMigration":91})
            } else {
                json!({"targetVersion":"1.1.0"})
            }]
        );
        seen.set("One update sent");
    });
    let wire = server.clone();
    on_key("ctrl+shift+n", move |_| {
        assert!(
            wire.calls(MANAGED_UPDATE).is_empty(),
            "sent to a denied or replacement session"
        );
        if about {
            let specs = match scenario {
                ManagedScenario::Downgrade
                | ManagedScenario::RespawnDowngrade
                | ManagedScenario::StableFromNightly => {
                    vec![json!({"spec":"latest"})]
                }
                ManagedScenario::Preview => vec![],
                _ => vec![json!({"spec":"nightly"})],
            };
            assert_eq!(wire.calls(RELEASE), specs);
        }
        seen.set("No update sent");
    });
    let wire = server.clone();
    on_key("ctrl+shift+p", move |_| {
        assert_eq!(wire.calls(MANAGED_UPDATE).len(), 1);
        stage.with(|stream| {
            stream
                .as_ref()
                .expect("running update")
                .unbounded_send(Ok(json!({"type":"progress","stage":"installing"})))
                .expect("installing")
        });
    });
    on_key("ctrl+shift+f", move |_| {
        let stream = stage.replace(None).expect("running update");
        stream.unbounded_send(Err(json!({"_tag":"ServerSelfUpdateError","reason":"Archive checksum verification failed."}))).expect("typed failure");
    });
    on_key("ctrl+shift+c", move |_| {
        let stream = stage.replace(None).expect("running update");
        stream.unbounded_send(Ok(json!({"type":"complete","result":{"method":"boot-service","targetVersion":target,"updateId":"trial"}}))).expect("accepted");
    });
    let reconnect = server.clone();
    on_key("ctrl+shift+r", move |_| {
        let wrong = matches!(
            scenario,
            ManagedScenario::ReconnectBeforeStart
                | ManagedScenario::LostReply
                | ManagedScenario::Rollback
        );
        if scenario == ManagedScenario::ReconnectBeforeStart {
            assert!(
                !reconnect.calls(LIFECYCLE).is_empty(),
                "start is already waiting for its session baseline"
            );
        }
        let version = if wrong { "1.0.0" } else { target };
        let outcome = if scenario == ManagedScenario::ReconnectBeforeStart
            || scenario == ManagedScenario::LostReply
        {
            json!(null)
        } else {
            let (status, reason) = if scenario == ManagedScenario::Rollback {
                ("rolled-back", Some("Launcher rolled back the trial."))
            } else {
                ("committed", None)
            };
            let mut result =
                json!({"id":"trial","status":status,"fromVersion":"1.0.0","targetVersion":target});
            if let Some(reason) = reason {
                result["reason"] = json!(reason);
            }
            result
        };
        reconnect.edit_config(|config| config["environment"]["serverVersion"] = json!(version));
        reconnect.set_lifecycle_ready(ready(version, true, outcome));
        reconnect.disconnect_sockets();
    });
    let restore = server.clone();
    on_key("ctrl+shift+b", move |_| {
        restore.edit_config(|config| config["environment"]["serverVersion"] = json!("0.9.0"));
        restore.set_lifecycle_ready(ready("0.9.0", true, json!(null)));
        restore.disconnect_sockets();
    });
    let dropper = server.clone();
    on_key("ctrl+shift+d", move |_| dropper.disconnect_sockets());
    if scenario == ManagedScenario::Preview {
        let client = client.clone();
        on_key("ctrl+shift+v", move |_| {
            let review = client.prepare_server_track_switch(
                &EnvironmentId("machine".into()),
                t3_contracts::ipc::DesktopUpdateChannelSchema::Nightly,
            );
            spawn(async move {
                let error = review
                    .await
                    .err()
                    .expect("preview switch refused by client");
                assert_eq!(error.to_string(), "This server runs a preview build.");
                seen.set("Preview switch refused");
            });
        });
    }
    let update_stage = signal("");
    let update_state = client
        .server_updates()
        .state(EnvironmentId("machine".into()));
    let mut updates = update_state.observe(0);
    spawn(async move {
        use t3_client::services::updates::{ServerUpdateStage, ServerUpdateState};
        while updates.next().await.is_some() {
            if matches!(
                update_state.snapshot().value.as_deref(),
                Some(ServerUpdateState::Running {
                    stage: ServerUpdateStage::Installing,
                    ..
                })
            ) {
                update_stage.set("Install progress received");
            }
        }
    });
    let expiration = clock.clone();
    on_key("ctrl+shift+t", move |_| expiration.advance(33 * 60_000));

    let phase = signal(String::new());
    let connection = client.clone();
    let mut changes = client.changes();
    spawn(async move {
        let mut last_phase = None;
        while changes.next().await.is_some() {
            let Some(entry) = connection
                .environments()
                .into_iter()
                .find(|entry| entry.id == EnvironmentId("machine".into()))
            else {
                continue;
            };
            phase.set(format!("Connection {:?}", entry.state.phase));
            if entry.state.phase == Phase::Backoff && last_phase != Some(Phase::Backoff) {
                clock.advance(1_000);
            }
            last_phase = Some(entry.state.phase);
        }
    });

    let nav = Navigator::new(if about {
        Route::Settings(SettingsPage::About)
    } else {
        Route::Home
    });
    provide_context(nav);
    let content = if about {
        provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
        shell::screen_for(SettingsPage::About, &client)
    } else {
        t3_ui::screens::updates::footer_for(&client, Some("1.1.0"))
    };
    toast_provider(
        view()
            .flex_1()
            .child(text(move || phase.get()))
            .child(text(move || seen.get()))
            .child(text(move || update_stage.get()))
            .child(content),
        Position::TopRight,
    )
}

fn managed(scenario: ManagedScenario) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<ManagedFixture>(move || ManagedProps {
            scenario: scenario as usize,
        }))
    };
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    config.environment.os = nsh_core::platform::Os::Linux;
    Headless::start(config).expect("headless managed server")
}

fn start_update(app: &mut Headless) {
    app.wait_for("role:button[Update server]")
        .expect("managed action allowed");
    app.press("role:button[Update server]").expect("start");
    app.wait_for("Downloading…").expect("started");
}

fn assert_sent(app: &mut Headless) {
    app.press_key("ctrl+shift+u")
        .expect("inspect the update payload");
    app.wait_for("One update sent").expect("one update sent");
}

fn assert_not_sent(app: &mut Headless) {
    app.press_key("ctrl+shift+n")
        .expect("inspect the update payload");
    app.wait_for("No update sent").expect("no update");
}

fn wait_for_outcome(app: &mut Headless, message: &str) {
    app.press_key("ctrl+shift+c").expect("launcher accepted");
    app.wait_for("Restarting…").expect("waiting for reconnect");
    assert!(!app.screen().shows(message));
    app.press_key("ctrl+shift+r").expect("server restarts");
    app.wait_for(message).expect("show result after reconnect");
}

#[test]
fn managed_update_progress_and_success_wait_for_the_reconnected_server() {
    let mut app = managed(ManagedScenario::Success);
    start_update(&mut app);
    assert_sent(&mut app);
    app.press_key("ctrl+shift+p")
        .expect("installer finishes staging");
    app.wait_for("Install progress received")
        .expect("installing stage");
    app.wait_for("Downloading…")
        .expect("downloading label during installation");
    assert!(!app.screen().shows("Installing…"));
    wait_for_outcome(&mut app, "Reconnected on t3@1.1.0.");
    assert!(!app.screen().shows("Fake host · 1.0.0 → 1.1.0"));
}

#[test]
fn managed_update_policy_and_permission_gate_the_action() {
    let mut denied = managed(ManagedScenario::PolicyOff);
    denied
        .wait_for("Acme manages T3 Code updates.")
        .expect("policy displayed");
    assert!(!denied.screen().shows("Update server"));
    assert_not_sent(&mut denied);
    let mut no_scope = managed(ManagedScenario::NoPermission);
    no_scope
        .wait_for("Fake host · 1.0.0 → 1.1.0")
        .expect("version notice still visible");
    assert!(!no_scope.screen().shows("Update server"));
    assert_not_sent(&mut no_scope);
}

#[test]
fn managed_update_reports_the_servers_typed_failure() {
    let mut app = managed(ManagedScenario::Failure);
    start_update(&mut app);
    assert_sent(&mut app);
    app.press_key("ctrl+shift+f")
        .expect("installer reports typed failure");
    app.wait_for("Archive checksum verification failed.")
        .expect("specific typed failure");
    assert!(!app.screen().shows("Restarting…"));
}

#[test]
fn managed_update_reports_the_rollback_reason_after_reconnect() {
    let mut app = managed(ManagedScenario::Rollback);
    start_update(&mut app);
    assert_sent(&mut app);
    wait_for_outcome(&mut app, "Launcher rolled back the trial.");
    assert!(!app.screen().shows("Reconnected on t3@1.1.0."));
}

#[test]
fn managed_update_does_not_start_on_a_replaced_session() {
    let mut app = managed(ManagedScenario::ReconnectBeforeStart);
    start_update(&mut app);
    assert_not_sent(&mut app);
    app.press_key("ctrl+shift+r")
        .expect("connection lost while preparing");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("session binding refusal");
    assert_not_sent(&mut app);
}

#[test]
fn managed_update_lost_before_progress_reports_uncertainty_immediately() {
    let mut app = managed(ManagedScenario::LostReply);
    start_update(&mut app);
    assert_sent(&mut app);
    app.press_key("ctrl+shift+r")
        .expect("connection lost before progress");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("immediate uncertain result");
    app.wait_for("role:button[Update server]")
        .expect("retry available");
    assert!(!app.screen().shows("Restarting…"));
    assert_sent(&mut app);
}

#[test]
fn managed_update_lost_after_progress_waits_for_readiness_without_resending() {
    let mut app = managed(ManagedScenario::LostReply);
    start_update(&mut app);
    assert_sent(&mut app);
    app.press_key("ctrl+shift+p").expect("install progress");
    app.wait_for("Install progress received")
        .expect("installing stage");
    app.press_key("ctrl+shift+r")
        .expect("connection lost after progress");
    app.wait_for("Restarting…")
        .expect("waiting for replacement");
    app.press_key("ctrl+shift+t")
        .expect("advance verification deadline");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("uncertain result");
    assert_sent(&mut app);
}

fn select_nightly(app: &mut Headless) {
    app.wait_for("role:combobox[Update track]")
        .expect("track setting mounted");
    assert!(app.screen().shows("Stable"));
    app.press("role:combobox[Update track]")
        .expect("open track choices");
    app.press("role:option[Nightly]").expect("review Nightly");
}

#[test]
fn about_switches_the_managed_track_after_registry_check_and_confirmation() {
    let mut app = managed(ManagedScenario::Track);
    select_nightly(&mut app);
    app.wait_for(&format!("Install t3@{NIGHTLY} and restart the server?"))
        .expect("review checked release");
    assert_not_sent(&mut app);
    app.press("role:button[Switch to Nightly]")
        .expect("confirm");
    app.wait_for("Downloading…").expect("started track switch");
    assert_sent(&mut app);
    wait_for_outcome(&mut app, &format!("Reconnected on t3@{NIGHTLY}."));
    assert!(app.screen().shows("Nightly"));
}

fn assert_database_refusal(scenario: ManagedScenario, reason: &str) {
    let mut app = managed(scenario);
    select_nightly(&mut app);
    app.wait_for(reason)
        .expect("database refusal with next step");
    assert_not_sent(&mut app);
}

#[test]
fn about_explains_an_incompatible_database() {
    assert_database_refusal(
        ManagedScenario::TrackBlocked,
        &format!(
            "This database has changes t3@{NIGHTLY} does not support yet. Stay on Stable until Nightly has them."
        ),
    );
}

#[test]
fn about_explains_a_server_missing_a_database_migration() {
    assert_database_refusal(
        ManagedScenario::UnknownDatabase,
        "This server predates database checks. Update it on Stable first.",
    );
}

#[test]
fn about_explains_a_release_missing_a_database_migration() {
    assert_database_refusal(
        ManagedScenario::UnknownReleaseDatabase,
        &format!("t3@{NIGHTLY} predates database checks. Wait for a newer Nightly release."),
    );
}

fn select_stable(app: &mut Headless) {
    app.wait_for("role:combobox[Update track]").expect("track");
    app.press("role:combobox[Update track]")
        .expect("open choices");
    app.press("role:option[Stable]").expect("pick Stable");
}

#[test]
fn about_refuses_an_older_release_on_a_boot_service() {
    let mut app = managed(ManagedScenario::Downgrade);
    select_stable(&mut app);
    app.wait_for("Run `t3 update --channel stable --allow-downgrade` on this server.")
        .expect("manual downgrade instruction");
    assert!(
        !app.screen()
            .shows("Install t3@1.1.0 and restart the server?")
    );
    assert_not_sent(&mut app);
}

#[test]
fn about_allows_an_older_release_on_a_respawn_server() {
    let mut app = managed(ManagedScenario::RespawnDowngrade);
    select_stable(&mut app);
    app.wait_for("Install t3@1.1.0 and restart the server?")
        .expect("respawn servers never hit the boot-service downgrade block");
    assert!(
        !app.screen()
            .shows("Run `t3 update --channel stable --allow-downgrade` on this server.")
    );
    assert_not_sent(&mut app);
}

#[test]
fn about_offers_stable_after_nightly_with_the_same_core_version() {
    let mut app = managed(ManagedScenario::StableFromNightly);
    select_stable(&mut app);
    app.wait_for("Install t3@1.1.0 and restart the server?")
        .expect("stable outranks the nightly prerelease");
    assert_not_sent(&mut app);
}

#[test]
fn about_identifies_preview_and_offers_no_switch() {
    let mut app = managed(ManagedScenario::Preview);
    app.wait_for("This server runs a preview build.")
        .expect("preview label");
    assert_eq!(
        app.screen().count("role:combobox[Update track]").unwrap(),
        0
    );
    assert_not_sent(&mut app);
}

#[test]
fn client_refuses_track_switches_from_preview() {
    let mut app = managed(ManagedScenario::Preview);
    app.wait_for("Connection Connected")
        .expect("preview connected");
    app.press_key("ctrl+shift+v")
        .expect("ask client to review preview");
    app.wait_for("Preview switch refused")
        .expect("client refuses preview");
    assert_not_sent(&mut app);
}

#[test]
fn about_reports_a_changed_session_after_an_earlier_failure() {
    let mut app = managed(ManagedScenario::Track);
    let review = format!("Install t3@{NIGHTLY} and restart the server?");
    select_nightly(&mut app);
    app.wait_for(&review).expect("review checked release");
    app.press("role:button[Switch to Nightly]")
        .expect("confirm");
    app.wait_for("Downloading…").expect("started");
    assert_sent(&mut app);
    app.press_key("ctrl+shift+f").expect("fail first attempt");
    app.wait_for("Archive checksum verification failed.")
        .expect("first failure");

    select_nightly(&mut app);
    app.wait_for(&review).expect("review again");
    app.press_key("ctrl+shift+d")
        .expect("replace session before confirm");
    app.wait_for("Connection Connected")
        .expect("replacement session");
    app.press("role:button[Switch to Nightly]")
        .expect("confirm stale review");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("session refusal for this attempt");
    assert!(!app.screen().shows("Archive checksum verification failed."));
    assert_sent(&mut app);
}

#[test]
fn managed_update_success_disappears_when_the_version_changes() {
    let mut app = managed(ManagedScenario::Success);
    start_update(&mut app);
    wait_for_outcome(&mut app, "Reconnected on t3@1.1.0.");
    app.press_key("ctrl+shift+b")
        .expect("host later runs an older version");
    let version = "Fake host · 0.9.0 → 1.1.0";
    if !app.screen().shows(version) {
        app.wait_for("Connection Backoff")
            .expect("old socket dropped");
        app.press_key("ctrl+shift+t")
            .expect("advance reconnect timer");
    }
    app.wait_for(version).expect("new version observed");
    assert!(!app.screen().shows("Reconnected on t3@1.1.0."));

    app.press_key("ctrl+shift+r")
        .expect("host later returns to 1.1.0 without a new update");
    if !app.screen().shows("Connection Connected") {
        app.wait_for("Connection Backoff")
            .expect("rollback socket dropped");
        app.press_key("ctrl+shift+t")
            .expect("advance reconnect timer");
    }
    app.wait_for("Connection Connected")
        .expect("reconnected on 1.1.0");
    assert!(!app.screen().shows(version));
    assert_sent(&mut app);
    assert!(!app.screen().shows("Reconnected on t3@1.1.0."));
    assert!(!app.screen().shows("Dismiss"));
}

#[test]
fn managed_update_result_has_a_short_visible_dismiss_label() {
    let mut app = managed(ManagedScenario::Success);
    start_update(&mut app);
    wait_for_outcome(&mut app, "Reconnected on t3@1.1.0.");
    app.wait_for("role:button[Dismiss server update result]")
        .expect("accessible name");
    app.wait_for("text:Dismiss").expect("short visible label");
    app.press("role:button[Dismiss server update result]")
        .expect("dismiss");
    assert!(!app.screen().shows("Reconnected on t3@1.1.0."));
}
