//! Settings task and archive screens against the paired client and headless NSH.

use futures::{FutureExt, channel::mpsc};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::rc::Rc;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, shell as fixture_shell},
    },
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    runtime::{Rt, host::Choice},
    screens::{archived, settings::shell},
    state::{
        nav::{Navigator, Route, SettingsPage},
        url::{Location, UrlClient, UrlRequest, UrlSnapshot, UrlState},
    },
    theme,
};

const SUBSCRIBE: &str = "scheduledTasks.subscribe";
const ARCHIVE: &str = "orchestration.getArchivedShellSnapshot";
const UPSERT: &str = "scheduledTasks.upsert";
const ENABLE: &str = "scheduledTasks.setEnabled";
const RUN: &str = "scheduledTasks.runNow";
const DELETE: &str = "scheduledTasks.delete";
const DISPATCH: &str = "orchestration.dispatchCommand";

fn task() -> Value {
    json!({
        "id":"daily", "title":"Daily summary", "prompt":"Summarize activity",
        "enabled":true, "schedule":{"type":"interval","everyMs":900000},
        "projectId":"project", "threadId":null, "workspaceStrategy":{"type":"root"},
        "modelSelection":{"instanceId":"codex","model":"gpt-5.4","options":{"reasoningEffort":"high"}},
        "runtimeMode":"full-access", "interactionMode":"default", "createdBy":"user",
        "creationSource":"web", "createdAt":"2026-11-21T00:00:00.000Z",
        "updatedAt":"2026-11-21T00:00:00.000Z", "nextRunAt":null, "lastRunAt":null,
        "lastRunStatus":"never", "lastRunError":null, "runCount":0
    })
}

fn archives(scoped: bool) -> (Value, [Value; 3]) {
    let mut shell = fixture_shell(&[("older", "Older archive"), ("newer", "Newer archive")]);
    let mut older = shell["threads"][0].clone();
    older["archivedAt"] = json!("2026-11-21T00:00:00.000Z");
    let mut newer = shell["threads"][1].clone();
    newer["archivedAt"] = json!("2026-11-22T00:00:00.000Z");
    if scoped {
        let mut project = shell["projects"][0].clone();
        project["id"] = json!("other");
        project["title"] = json!("Other project");
        project["workspaceRoot"] = json!("/workspace/other");
        shell["projects"]
            .as_array_mut()
            .expect("projects")
            .push(project);
        older["projectId"] = json!("other");
    }
    shell["threads"] = json!([]);
    let projects = &shell["projects"];
    let snapshots = [
        json!({"schemaVersion":1,"snapshotSequence":1,"projects":projects,"threads":[older,newer]}),
        json!({"schemaVersion":1,"snapshotSequence":2,"projects":projects,"threads":[older]}),
        json!({"schemaVersion":1,"snapshotSequence":3,"projects":projects,"threads":[]}),
    ];
    (shell, snapshots)
}

#[derive(Clone, Copy, PartialEq, Eq, Default, PropEnum)]
enum Case {
    #[default]
    Normal,
    MixedArchive,
    ArchiveBackground,
    ArchiveLaggingShell,
    ArchiveReconnect,
    ArchiveErrorReconnect,
    StandaloneArchive,
    TaskReconnect,
    TaskRepair,
    TaskScheduleChange,
    TaskScopeChange,
    WorktreeBranch,
    DisabledProvider,
    ArchiveLiveChange,
    ReadOnly,
    BlockedWebhook,
    FixedTime,
    Once,
    Webhook,
    EditableFocus,
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    archive: bool,
    scoped: bool,
    error: bool,
    case: Case,
}

struct TestUrls;

impl UrlClient for TestUrls {
    fn watch(&self) -> futures::stream::LocalBoxStream<'static, UrlSnapshot> {
        use futures::StreamExt;
        futures::stream::pending().boxed_local()
    }

    fn navigate(
        &self,
        _: UrlRequest,
    ) -> futures::future::LocalBoxFuture<'static, Result<(), t3_ui::i18n::Text>> {
        async { Ok(()) }.boxed_local()
    }
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let page = if props.archive {
        SettingsPage::Archived
    } else {
        SettingsPage::ScheduledTasks
    };
    let route = if props.case == Case::StandaloneArchive {
        Route::Archived
    } else {
        Route::Settings(page)
    };
    let nav = Navigator::new(route);
    provide_context(nav);
    if props.case == Case::TaskScopeChange {
        let urls = UrlState::install(
            Location::resolve("/settings/scheduled-tasks", None),
            nav,
            Rc::new(TestUrls),
        );
        provide_context(urls);
        on_key("ctrl+shift+r", move |_| {
            urls.accept(
                Location::resolve("/settings/scheduled-tasks?machine=env", None),
                nav,
            );
        });
    }
    let owner = Owner::current();
    let spawn: Spawner = Rc::new(move |future| {
        owner.run(|| {
            nsh_core::prelude::spawn(future);
        });
    });
    let server = FakeEnvironment::new("env", spawn.clone());
    if props.case == Case::ReadOnly {
        server.set_permissions(&["orchestration:read"]);
    } else {
        server.set_permissions(&["orchestration:read", "orchestration:operate"]);
    }
    let task_updates = if props.archive {
        server.register(ARCHIVE, CallKind::Unary);
        let (mut shell, mut snapshots) = archives(props.scoped);
        if props.case == Case::MixedArchive {
            let mut live = snapshots[0]["threads"][0].clone();
            live["archivedAt"] = Value::Null;
            shell["threads"] = json!([live]);
            snapshots[0]["threads"][1]["deletedAt"] = json!("2026-11-23T00:00:00.000Z");
            let mut retained = snapshots[0]["threads"][1].clone();
            retained["id"] = json!("retained");
            retained["title"] = json!("Still archived");
            retained["deletedAt"] = Value::Null;
            snapshots[0]["threads"]
                .as_array_mut()
                .expect("archive rows")
                .push(retained);
        }
        if props.case == Case::ArchiveLaggingShell {
            shell = fixture_shell(&[("newer", "Still active in the older shell")]);
            shell["snapshotSequence"] = json!(0);
        }
        if props.case == Case::ArchiveBackground {
            server.stream_snapshot("orchestration.subscribeShell", vec![
                json!({"kind":"snapshot","snapshot":shell}),
                json!({"kind":"synchronized"}),
                json!({"kind":"thread.removed","threadId":"newer","location":"active","sequence":2}),
                json!({"kind":"thread.removed","threadId":"older","location":"active","sequence":3}),
            ]);
        } else if props.case == Case::ArchiveLiveChange {
            let updates = server.stream_updates("orchestration.subscribeShell");
            updates
                .unbounded_send(json!({"kind":"snapshot","snapshot":shell}))
                .expect("initial live shell");
            updates
                .unbounded_send(json!({"kind":"synchronized"}))
                .expect("live shell synchronized");
            on_key("ctrl+shift+r", move |_| {
                let mut shell = fixture_shell(&[("older", "Returned to live threads")]);
                shell["snapshotSequence"] = json!(2);
                updates
                    .unbounded_send(json!({"kind":"snapshot","snapshot":shell}))
                    .expect("live thread restored by another client");
                updates
                    .unbounded_send(json!({"kind":"synchronized"}))
                    .expect("live shell synchronized");
            });
        } else {
            server.set_shell(shell);
        }
        if props.error {
            let reply = std::cell::RefCell::new(Some(server.defer_reply(ARCHIVE)));
            on_key("ctrl+shift+y", move |_| {
                if let Some(reply) = reply.borrow_mut().take() {
                    reply.send(Err(json!({"_tag":"OrchestrationV2GetShellSnapshotError","message":"credential=secret"})))
                        .expect("archive error delivered");
                }
            });
        } else if matches!(props.case, Case::ArchiveReconnect | Case::StandaloneArchive) {
            server.reply(ARCHIVE, Ok(snapshots[0].clone()));
        } else if props.scoped {
            for _ in 0..3 {
                server.reply(ARCHIVE, Ok(snapshots[0].clone()));
            }
        } else {
            for snapshot in snapshots {
                server.reply(ARCHIVE, Ok(snapshot));
            }
        }
        None
    } else {
        server.set_shell(fixture_shell(&[]));
        server.register(SUBSCRIBE, CallKind::Stream);
        for method in [UPSERT, ENABLE, RUN, DELETE] {
            server.register(method, CallKind::Unary);
        }
        if props.case == Case::BlockedWebhook {
            server.edit_config(|config| {
                config["managedPolicy"] = json!({"organization":"Fixture policy","lockedSettings":[],"limits":{"webhookTasks":false}});
            });
        }
        if props.case == Case::DisabledProvider {
            server.edit_config(|config| {
                let provider = |id, enabled, model| {
                    json!({
                        "instanceId":id, "driver":"codex", "displayName":id,
                        "enabled":enabled, "installed":true, "version":"1.0.0",
                        "status":"ready", "auth":{"status":"authenticated"},
                        "checkedAt":"2026-11-21T00:00:00.000Z", "slashCommands":[], "skills":[],
                        "models":[{"slug":model,"name":model,"capabilities":null,"isCustom":false}]
                    })
                };
                config["providers"] = json!([
                    provider("codex", false, "gpt-5.4"),
                    provider("backup", true, "backup-model"),
                ]);
            });
        }
        if props.case == Case::Once {
            server.edit_config(|config| {
                config["environment"]["capabilities"]["oneTimeSchedules"] = json!(true);
            });
        }
        let mut updated = task();
        updated["title"] = json!("Edited summary");
        server.reply(UPSERT, Ok(json!({"task":updated})));
        updated["enabled"] = json!(false);
        server.reply(ENABLE, Ok(json!({"task":updated})));
        updated["enabled"] = json!(true);
        server.reply(ENABLE, Ok(json!({"task":updated})));
        updated["lastRunStatus"] = json!("succeeded");
        server.reply(RUN, Ok(json!({"task":updated})));
        server.reply(DELETE, Ok(json!({"id":"daily"})));
        if props.error {
            server.reply(
                SUBSCRIBE,
                Err(json!({"_tag":"ScheduledTaskError","message":"Schedule read failed"})),
            );
            None
        } else {
            let updates = server.stream_updates(SUBSCRIBE);
            if props.case == Case::TaskScopeChange {
                server.stream_snapshot(SUBSCRIBE, vec![json!({"tasks":[task()],"timeZone":"UTC"})]);
            }
            Some(updates)
        }
    };
    let extra = (props.case == Case::TaskScopeChange).then(|| {
        let other = FakeEnvironment::at_origin("other", "https://other.test", spawn.clone());
        other.edit_config(|config| config["environment"]["label"] = json!("Remote machine"));
        other.set_shell(fixture_shell(&[]));
        other.register(SUBSCRIBE, CallKind::Stream);
        let mut remote = task();
        remote["title"] = json!("Remote summary");
        other.stream_snapshot(SUBSCRIBE, vec![json!({"tasks":[remote],"timeZone":"UTC"})]);
        other
    });
    let platform = extra.as_ref().map_or_else(
        || server.platform(),
        |other| server.platform().with_environment(other),
    );
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let bindings = (props.case == Case::EditableFocus).then(|| {
        use t3_ui::keys::bindings::{Keybindings, bindings_host};

        let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
        provide_context(keys);
        super::sh_keys::register_editable_focus_probe(keys);
        bindings_host(keys)
    });
    let primary_pairing = client.pair(server.pairing());
    let pairing_client = client.clone();
    spawn(
        async move {
            primary_pairing.await.expect("pair the fixture");
            if let Some(extra) = extra {
                pairing_client
                    .pair(extra.pairing())
                    .await
                    .expect("pair the second environment");
            }
        }
        .boxed_local(),
    );
    if props.case == Case::ArchiveErrorReconnect {
        let held = stored(None);
        let reconnect_server = server.clone();
        let replacement_server = server.clone();
        let client = client.clone();
        let spawn = spawn.clone();
        on_key("ctrl+shift+r", move |_| {
            held.replace(Some(reconnect_server.defer_socket()));
            spawn(
                client
                    .reconnect(&t3_client::types::EnvironmentId("env".into()))
                    .map(|result| result.expect("reconnect fixture"))
                    .boxed_local(),
            );
        });
        on_key("ctrl+shift+t", move |_| {
            let (_, snapshots) = archives(false);
            replacement_server.reply(ARCHIVE, Ok(snapshots[0].clone()));
            held.replace(None)
                .expect("held handshake")
                .send(())
                .expect("resume handshake");
        });
    }
    if matches!(
        props.case,
        Case::ArchiveReconnect | Case::StandaloneArchive | Case::TaskReconnect
    ) {
        let server = server.clone();
        let client = client.clone();
        let spawn = spawn.clone();
        let case = props.case;
        on_key("ctrl+shift+r", move |_| {
            if case == Case::StandaloneArchive {
                let (shell, mut snapshots) = archives(false);
                server.set_shell(shell);
                snapshots[0]["threads"][0]["title"] = json!("Reconnected archive");
                server.reply(ARCHIVE, Ok(snapshots[0].clone()));
            } else if case == Case::ArchiveReconnect {
                let mut shell = fixture_shell(&[("older", "Returned to live threads")]);
                shell["snapshotSequence"] = json!(0);
                server.set_shell(shell);
                server.reply(
                    ARCHIVE,
                    Err(json!({"_tag":"OrchestrationV2GetShellSnapshotError","message":"Archive refresh failed"})),
                );
            } else {
                server.stream_snapshot(SUBSCRIBE, vec![json!({"tasks":[],"timeZone":"UTC"})]);
            }
            let reconnect = client.reconnect(&t3_client::types::EnvironmentId("env".into()));
            spawn(
                reconnect
                    .map(|result| result.expect("reconnect fixture"))
                    .boxed_local(),
            );
        });
    }
    if props.case == Case::TaskRepair {
        let server = server.clone();
        let client = client.clone();
        on_key("ctrl+shift+r", move |_| {
            let server = server.clone();
            let client = client.clone();
            spawn(
                async move {
                    let environment = t3_client::types::EnvironmentId("env".into());
                    client.remove(&environment).await.expect("forget fixture");
                    let mut row = task();
                    row["title"] = json!("Re-paired summary");
                    server
                        .stream_snapshot(SUBSCRIBE, vec![json!({"tasks":[row],"timeZone":"UTC"})]);
                    client
                        .pair(server.pairing())
                        .await
                        .expect("re-pair fixture");
                }
                .boxed_local(),
            );
        });
    }
    let observed = signal(String::new());
    let refresh = server.clone();
    on_key("ctrl+shift+u", move |_| {
        let calls = [UPSERT, ENABLE, RUN, DELETE, DISPATCH].map(|method| refresh.calls(method));
        let calls = serde_json::to_string(&calls).expect("serialize observed RPCs");
        observed.set(format!("Settings RPCs {calls}"));
    });
    if let Some(updates) = task_updates {
        let index = signal(0);
        let case = props.case;
        on_key("ctrl+shift+y", move |_| {
            publish_task(&updates, index.get(), case);
            index.update(|i| *i += 1);
        });
    }
    t3_ui::ui::toast::toast_provider(
        view()
            .flex_1()
            .child(text(move || observed.get()))
            .child(bindings)
            .child(if props.case == Case::StandaloneArchive {
                archived::screen_for(&client)
            } else {
                shell::screen_for(page, &client)
            })
            .child(t3_ui::ui::confirm::confirm_dialog_host()),
        t3_ui::ui::toast::Position::TopRight,
    )
}

pub fn read_calls(app: &mut Headless) -> [Vec<Value>; 5] {
    app.press_key("ctrl+shift+u").expect("read calls");
    app.screen()
        .texts()
        .into_iter()
        .find_map(|text| {
            text.strip_prefix("Settings RPCs ")
                .map(|value| serde_json::from_str(value).expect("deserialize fixture calls"))
        })
        .expect("fixture displayed the calls")
}

fn publish_task(updates: &mpsc::UnboundedSender<Value>, step: usize, case: Case) {
    let mut row = task();
    match case {
        Case::BlockedWebhook | Case::Webhook => {
            row["schedule"] = json!({"type":"webhook","signature":null});
        }
        Case::TaskScheduleChange if step > 0 => {
            row["schedule"] = json!({"type":"webhook","signature":null});
        }
        Case::WorktreeBranch => {
            row["workspaceStrategy"]["branch"] = json!("old-branch");
        }
        Case::FixedTime => {
            row["schedule"] = json!({"type":"fixed_time","timeOfDay":"09:00","weekdays":[1]});
        }
        Case::Once => {
            row["schedule"] = json!({"type":"once","runAt":"2026-12-01T14:00:00Z"});
        }
        _ => {}
    }
    if step >= 1 {
        row["title"] = json!("Edited summary");
    }
    if step == 2 {
        row["enabled"] = json!(false);
    }
    if step >= 4 {
        row["lastRunStatus"] = json!("succeeded");
    }
    let tasks = if step < 5 { vec![row] } else { vec![] };
    updates
        .unbounded_send(json!({"tasks":tasks,"timeZone":"America/New_York"}))
        .expect("list stream is open");
}

pub fn start(archive: bool, scoped: bool) -> Headless {
    start_with(archive, scoped, false, Case::Normal)
}
pub fn error_fixture(archive: bool) -> Headless {
    start_with(archive, false, true, Case::Normal)
}
pub fn mixed_archive_fixture() -> Headless {
    start_with(true, false, false, Case::MixedArchive)
}
pub fn archive_background_fixture() -> Headless {
    start_with(true, false, false, Case::ArchiveBackground)
}
pub fn lagging_archive_shell_fixture() -> Headless {
    start_with(true, false, false, Case::ArchiveLaggingShell)
}
pub fn reconnect_archive_fixture() -> Headless {
    start_with(true, false, false, Case::ArchiveReconnect)
}
pub fn reconnect_archive_error_fixture() -> Headless {
    start_with(true, false, true, Case::ArchiveErrorReconnect)
}
pub fn standalone_archive_fixture() -> Headless {
    start_with(true, false, false, Case::StandaloneArchive)
}
pub fn live_change_archive_fixture() -> Headless {
    start_with(true, false, false, Case::ArchiveLiveChange)
}
fn start_with(archive: bool, scoped: bool, error: bool, case: Case) -> Headless {
    let (width, height) = crate::support::DESKTOP;
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(width), px(height)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            archive,
            scoped,
            error,
            case,
        }))
    };
    if archive {
        config.environment.os = nsh_core::platform::Os::Linux;
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    Headless::start(config).expect("start settings fixture")
}

#[test]
fn list_edit_disable_enable_run_and_delete() {
    let mut app = start(false, false);
    app.wait_for("Loading scheduled tasks")
        .expect("initial loading state");
    app.press_key("ctrl+shift+y").expect("publish the list");
    app.wait_for("Daily summary")
        .expect("list from the live stream");
    app.press("role:button[Edit Daily summary]")
        .expect("edit the task");
    app.wait_for("Edit task").expect("editor opens");
    app.clear("label:Title").expect("clear the title");
    app.type_text("label:Title", "Edited summary")
        .expect("edit title");
    app.press("role:button[Save task]").expect("save the task");
    app.wait_for_gone("role:button[Save task]", nsh_testing::WAIT)
        .expect("editor closes on success");
    app.press_key("ctrl+shift+y").expect("publish edit");
    app.wait_for("Edited summary").expect("live edit");
    app.press("role:switch[Enable Edited summary]")
        .expect("disable");
    app.press_key("ctrl+shift+y").expect("publish paused task");
    app.wait_for("Every 15 min · Paused")
        .expect("paused status");
    app.press("role:switch[Enable Edited summary]")
        .expect("enable");
    app.press_key("ctrl+shift+y").expect("publish enabled task");
    app.wait_for("Every 15 min · Not scheduled")
        .expect("enabled status");
    app.press("role:button[Run now Edited summary]")
        .expect("open confirmation");
    app.wait_for(r#"Run "Edited summary" now?"#)
        .expect("run asks first");
    app.press("role:button[Cancel]").expect("cancel the run");
    let [_, enabled, run, delete, _] = read_calls(&mut app);
    assert_eq!(
        enabled,
        vec![
            json!({"enabled":false,"id":"daily"}),
            json!({"enabled":true,"id":"daily"})
        ]
    );
    assert!(run.is_empty());
    assert!(delete.is_empty());
    app.wait_for_gone("role:button[Confirm]", nsh_testing::WAIT)
        .expect("cancel dismisses confirmation");
    app.press("role:button[Run now Edited summary]")
        .expect("request the run again");
    app.press("role:button[Confirm]").expect("confirm run");
    app.press_key("ctrl+shift+y")
        .expect("publish completed run");
    app.wait_for("Every 15 min · Not scheduled · Succeeded")
        .expect("run status");
    app.press("role:button[Delete Edited summary]")
        .expect("open confirmation");
    app.wait_for(r#"Delete "Edited summary"?"#)
        .expect("delete asks first");
    app.press("role:button[Confirm]").expect("confirm delete");
    app.press_key("ctrl+shift+y").expect("publish deletion");
    app.wait_for("No scheduled tasks").expect("empty state");
    let [upserts, _, run, delete, _] = read_calls(&mut app);
    assert_eq!(run, vec![json!({"id":"daily"})]);
    assert_eq!(delete, vec![json!({"id":"daily"})]);
    let [upsert] = upserts.as_slice() else {
        panic!("expected one saved edit: {upserts:?}")
    };
    assert_eq!(upsert["title"], "Edited summary");
    assert_eq!(upsert["requireExisting"], true);
    assert_eq!(
        upsert["modelSelection"]["options"],
        json!([{"id":"reasoningEffort","value":"high"}])
    );
}

#[test]
fn list_failure_is_distinct_from_empty() {
    let mut app = error_fixture(false);
    app.wait_for("Could not load scheduled tasks")
        .expect("failed list state");
    assert!(app.screen().shows("Schedule read failed"));
    assert!(!app.screen().shows("No scheduled tasks"));
}

#[test]
fn reconnect_and_task_removal_cancel_a_pending_run() {
    let mut app = start_with(false, false, false, Case::TaskReconnect);
    app.wait_for("Loading scheduled tasks")
        .expect("task stream opened");
    app.press_key("ctrl+shift+y").expect("publish task");
    app.wait_for("Daily summary").expect("scheduled row");
    app.press("role:button[Run now Daily summary]")
        .expect("request run");
    app.press_key("ctrl+shift+r")
        .expect("reconnect with no tasks");
    app.wait_for("No scheduled tasks")
        .expect("new session's task list");
    app.press("role:button[Confirm]")
        .expect("confirm stale run");
    let [_, _, runs, _, _] = read_calls(&mut app);
    assert!(runs.is_empty(), "stale confirmation sent a run: {runs:?}");
    assert!(!app.screen().shows("Could not update scheduled task"));
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("an informational refusal");
}

#[test]
fn repairing_cancels_confirmations_even_when_the_task_still_exists() {
    for action in ["Run now", "Delete"] {
        let mut app = start_with(false, false, false, Case::TaskRepair);
        app.wait_for("Loading scheduled tasks")
            .expect("task stream opened");
        app.press_key("ctrl+shift+y").expect("publish task");
        app.wait_for("Daily summary").expect("scheduled row");
        app.press(&format!("role:button[{action} Daily summary]"))
            .expect("request action");
        app.wait_for("role:button[Confirm]")
            .expect("confirmation open");
        app.press_key("ctrl+shift+r").expect("re-pair environment");
        app.wait_for("Re-paired summary")
            .expect("same task loaded from the replacement session");
        app.press("role:button[Confirm]")
            .expect("confirm stale action");
        let [_, _, runs, deletes, _] = read_calls(&mut app);
        assert!(
            runs.is_empty() && deletes.is_empty(),
            "stale {action} crossed the re-pair: runs={runs:?}, deletes={deletes:?}"
        );
        assert!(!app.screen().shows("Could not update scheduled task"));
        app.wait_for("Connection or selection changed. Review and try again.")
            .expect("an informational refusal");

        app.press(&format!("role:button[{action} Re-paired summary]"))
            .expect("request action in the current session");
        app.press("role:button[Confirm]")
            .expect("confirm current action");
        let [_, _, runs, deletes, _] = read_calls(&mut app);
        let sent = if action == "Run now" { runs } else { deletes };
        assert_eq!(sent, vec![json!({"id":"daily"})]);
    }
}

#[test]
fn live_schedule_type_change_cancels_a_pending_delete() {
    let mut app = start_with(false, false, false, Case::TaskScheduleChange);
    app.wait_for("Loading scheduled tasks")
        .expect("task stream opened");
    app.press_key("ctrl+shift+y")
        .expect("publish interval task");
    app.wait_for("Daily summary").expect("scheduled row");
    app.press("role:button[Delete Daily summary]")
        .expect("request deletion");
    app.press_key("ctrl+shift+y")
        .expect("convert task to webhook");
    app.wait_for("On webhook · Listening")
        .expect("live schedule changed");
    app.press("role:button[Confirm]")
        .expect("confirm stale deletion");
    assert!(!app.screen().shows("Could not update scheduled task"));
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("an informational refusal");
    let [_, _, _, deletes, _] = read_calls(&mut app);
    assert!(
        deletes.is_empty(),
        "stale confirmation sent a delete: {deletes:?}"
    );
}

#[test]
fn read_only_connection_cannot_run_or_delete_tasks() {
    let mut app = start_with(false, false, false, Case::ReadOnly);
    app.wait_for("Loading scheduled tasks")
        .expect("task stream opened");
    app.press_key("ctrl+shift+y").expect("publish task");
    app.wait_for("Daily summary").expect("scheduled row");
    for button in [
        "Run now Daily summary",
        "Delete Daily summary",
        "Edit Daily summary",
    ] {
        let _ = app.press(&format!("role:button[{button}]"));
    }
    assert!(!app.screen().shows("Confirm"));
    assert!(!app.screen().shows("Save task"));
    let [saves, _, runs, deletes, _] = read_calls(&mut app);
    assert!(saves.is_empty() && runs.is_empty() && deletes.is_empty());
}

#[test]
fn narrowing_multi_environment_scope_cancels_a_pending_delete() {
    let mut app = start_with(false, false, false, Case::TaskScopeChange);
    app.wait_for("Loading scheduled tasks")
        .expect("primary task stream opened");
    app.press_key("ctrl+shift+y").expect("publish primary task");
    app.wait_for("Daily summary").expect("primary row");
    app.wait_for("Remote summary").expect("remote row");
    app.press("role:button[Delete Daily summary]")
        .expect("request deletion");
    app.press_key("ctrl+shift+r")
        .expect("scope to the primary environment");
    app.wait_for_gone("Remote summary", nsh_testing::WAIT)
        .expect("remote tasks out of scope");
    app.wait_for("Daily summary")
        .expect("the task itself still matches");
    app.press("role:button[Confirm]")
        .expect("confirm with a different scope");
    assert!(!app.screen().shows("Could not update scheduled task"));
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("an informational refusal");
    let [_, _, _, deletes, _] = read_calls(&mut app);
    assert!(
        deletes.is_empty(),
        "stale confirmation sent a delete: {deletes:?}"
    );
}

fn edit_task(case: Case) -> Headless {
    let mut app = start_with(false, false, false, case);
    app.wait_for("Loading scheduled tasks")
        .expect("task stream opened");
    app.press_key("ctrl+shift+y").expect("publish task");
    app.wait_for("Daily summary").expect("scheduled row");
    app.press("role:button[Edit Daily summary]")
        .expect("edit task");
    app.wait_for("Edit task").expect("editor opens");
    app
}

#[test]
fn policy_blocked_webhook_can_be_disabled_and_saved() {
    let mut app = edit_task(Case::BlockedWebhook);
    app.press("role:switch[Enabled]")
        .expect("turn the task off");
    app.press("role:button[Save task]")
        .expect("save disabled task");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1, "policy should allow disabling the webhook");
    assert_eq!(saves[0]["enabled"], false);
}

#[test]
fn last_fixed_time_weekday_stays_selected() {
    let mut app = edit_task(Case::FixedTime);
    app.press("role:checkbox[Mon]")
        .expect("try to uncheck Monday");
    app.press("role:button[Save task]")
        .expect("save Monday-only task");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1, "one edit should save");
    assert_eq!(saves[0]["schedule"]["weekdays"], json!([1]));
}

#[test]
fn switching_to_a_new_worktree_discards_the_old_branch() {
    let mut app = edit_task(Case::WorktreeBranch);
    app.press("role:combobox[Workspace]")
        .expect("open workspace choices");
    app.press("role:option[Create a new worktree]")
        .expect("choose new worktree");
    app.press("role:button[Save task]")
        .expect("save edited task");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    let workspace = &saves[0]["workspaceStrategy"];
    assert_eq!(workspace["type"], "worktree");
    assert!(
        workspace.get("branch").is_none(),
        "old branch leaked into {workspace}"
    );
}

#[test]
fn editing_a_task_with_a_disabled_provider_uses_an_available_model() {
    let mut app = edit_task(Case::DisabledProvider);
    app.press("role:button[Save task]")
        .expect("save edited task");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(
        saves[0]["modelSelection"],
        json!({"instanceId":"backup","model":"backup-model"})
    );
}

#[test]
fn date_only_once_schedule_is_rejected_before_saving() {
    let mut app = edit_task(Case::Once);
    app.clear("label:Run at").expect("clear the date");
    app.type_text("label:Run at", "2026-12-01")
        .expect("enter date without a time");
    app.press("role:button[Save task]")
        .expect("validate the schedule");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert!(saves.is_empty(), "date-only schedule was saved: {saves:?}");
}

#[test]
fn invalid_webhook_dedupe_and_filter_are_rejected_before_saving() {
    let mut app = edit_task(Case::Webhook);
    app.type_text("label:Duplicate request key", "literal")
        .expect("enter invalid template");
    app.press("role:button[Save task]")
        .expect("validate dedupe");
    app.wait_for("Use a valid request template for the replay and coalesce keys.")
        .expect("invalid template rejected");
    app.clear("label:Duplicate request key")
        .expect("clear template");
    app.type_text("label:Duplicate request key", "id={{body.id}}")
        .expect("enter a valid template");
    let too_many = json!(vec![json!({"path":"body.id","op":"exists"}); 17]).to_string();
    for (filter, message) in [
        (
            r#"[{"path":"wrong.event","op":"exists"}]"#,
            "Webhook filter paths must start with body, headers, or query.",
        ),
        (
            r#"[{"path":"body.event","op":"in","value":["a,b"]}]"#,
            "Use a non-empty list of values without commas or surrounding whitespace.",
        ),
        (&too_many, "Use at most 16 webhook filters."),
    ] {
        app.clear("label:Webhook filters (JSON)")
            .expect("clear filters");
        app.type_text("label:Webhook filters (JSON)", filter)
            .expect("enter invalid filter");
        app.press("role:button[Save task]")
            .expect("validate the webhook");
        app.wait_for(message).expect("invalid filter rejected");
        let [saves, _, _, _, _] = read_calls(&mut app);
        assert!(saves.is_empty(), "invalid webhook was saved: {saves:?}");
    }
}

#[test]
fn scheduled_task_config_mutations_wait_for_the_serial_lane() {
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use t3_client::{composition::ScheduledTaskAction, types::EnvironmentId};
    use t3_contracts::base_schemas::ScheduledTaskId;

    let mut pool = LocalPool::new();
    let executor = pool.spawner();
    let spawn: Spawner = Rc::new(move |future| executor.spawn_local(future).expect("spawn client"));
    let server = FakeEnvironment::new("env", spawn.clone());
    server.register(ENABLE, CallKind::Unary);
    server.register(RUN, CallKind::Unary);
    let first = server.defer_reply(ENABLE);
    server.reply(ENABLE, Ok(json!({"task":task()})));
    server.reply(RUN, Ok(json!({"task":task()})));
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    pool.run_until(client.pair(server.pairing()))
        .expect("pair fixture");
    pool.run_until_stalled();
    let environment = EnvironmentId("env".into());
    let id = ScheduledTaskId("daily".into());
    for enabled in [false, true] {
        spawn(
            client
                .scheduled_task_action(
                    environment.clone(),
                    ScheduledTaskAction::SetEnabled {
                        id: id.clone(),
                        enabled,
                    },
                )
                .map(|result| result.expect("config mutation"))
                .boxed_local(),
        );
    }
    spawn(
        client
            .scheduled_task_action(environment, ScheduledTaskAction::RunNow(id))
            .map(|result| result.expect("run now"))
            .boxed_local(),
    );
    pool.run_until_stalled();
    assert_eq!(
        server.calls(ENABLE),
        vec![json!({"id":"daily","enabled":false})]
    );
    assert_eq!(server.calls(RUN), vec![json!({"id":"daily"})]);
    first
        .send(Ok(json!({"task":task()})))
        .expect("release first config mutation");
    pool.run_until_stalled();
    assert_eq!(
        server.calls(ENABLE),
        vec![
            json!({"id":"daily","enabled":false}),
            json!({"id":"daily","enabled":true})
        ]
    );
}

#[test]
fn once_uses_target_zone_and_preserves_the_saved_offset_in_a_repeated_hour() {
    let mut app = edit_task(Case::Once);
    for invalid in [
        "2026-02-31T09:00:00Z",
        "2026-03-08T02:30",
        "9999-12-31T23:59-00:01",
        "0000-01-01T00:00+00:01",
    ] {
        app.clear("label:Run at").expect("clear time");
        app.type_text("label:Run at", invalid)
            .expect("enter invalid time");
        app.press("role:button[Save task]").expect("validate time");
        let [saves, _, _, _, _] = read_calls(&mut app);
        assert!(
            saves.is_empty(),
            "invalid time {invalid} was saved: {saves:?}"
        );
    }
    app.clear("label:Run at").expect("clear time");
    app.type_text("label:Run at", "2026-11-01T01:30")
        .expect("enter the repeated hour in the target zone");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:30:00.000Z");
}

#[test]
fn editable_focus_scheduled_task_multiline_prompt() {
    let mut app = start_with(false, false, false, Case::EditableFocus);
    app.wait_for("Loading scheduled tasks")
        .expect("loading tasks");
    app.press_key("ctrl+shift+y").expect("publish tasks");
    app.press("role:button[Edit Daily summary]")
        .expect("edit task");
    let prompt = "label:Prompt";
    super::sh_keys::expect_editable_focus_text(&mut app, prompt);
    app.press_key("enter").expect("insert a newline");
    app.press_keys(&["z", "x"]).expect("type the second line");
    assert_eq!(app.screen().input_text(prompt), Ok(Some("axz\nzx")));
}
