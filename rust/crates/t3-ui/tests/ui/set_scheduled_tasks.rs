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
    screens::settings::shell,
    state::nav::{Navigator, Route, SettingsPage},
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

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    archive: bool,
    scoped: bool,
    error: bool,
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let page = if props.archive {
        SettingsPage::Archived
    } else {
        SettingsPage::ScheduledTasks
    };
    provide_context(Navigator::new(Route::Settings(page)));
    let owner = Owner::current();
    let spawn: Spawner = Rc::new(move |future| {
        owner.run(|| {
            nsh_core::prelude::spawn(future);
        });
    });
    let server = FakeEnvironment::new("env", spawn.clone());
    server.set_permissions(&["orchestration:read", "orchestration:operate"]);
    let task_updates = if props.archive {
        server.register(ARCHIVE, CallKind::Unary);
        let (shell, snapshots) = archives(props.scoped);
        server.set_shell(shell);
        if props.error {
            let reply = std::cell::RefCell::new(Some(server.defer_reply(ARCHIVE)));
            on_key("ctrl+shift+y", move |_| {
                if let Some(reply) = reply.borrow_mut().take() {
                    reply.send(Err(json!({"_tag":"OrchestrationV2GetShellSnapshotError","message":"Archive read failed"})))
                        .expect("archive error delivered");
                }
            });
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
            Some(server.stream_updates(SUBSCRIBE))
        }
    };
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    spawn(
        client
            .pair(server.pairing())
            .map(|result| {
                result.expect("pair the fixture");
            })
            .boxed_local(),
    );
    let observed = signal(String::new());
    let refresh = server.clone();
    on_key("ctrl+shift+u", move |_| {
        let calls = [UPSERT, ENABLE, RUN, DELETE, DISPATCH].map(|method| refresh.calls(method));
        let calls = serde_json::to_string(&calls).expect("serialize observed RPCs");
        observed.set(format!("Settings RPCs {calls}"));
    });
    if let Some(updates) = task_updates {
        let index = signal(0);
        on_key("ctrl+shift+y", move |_| {
            publish_task(&updates, index.get());
            index.update(|i| *i += 1);
        });
    }
    view()
        .flex_1()
        .child(text(move || observed.get()))
        .child(shell::screen_for(page, &client))
        .child(t3_ui::ui::confirm::confirm_dialog_host())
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

fn publish_task(updates: &mpsc::UnboundedSender<Value>, step: usize) {
    let mut row = task();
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
        .unbounded_send(json!({"tasks":tasks,"timeZone":"UTC"}))
        .expect("list stream is open");
}

pub fn start(archive: bool, scoped: bool) -> Headless {
    start_with(archive, scoped, false)
}
pub fn error_fixture(archive: bool) -> Headless {
    start_with(archive, false, true)
}
fn start_with(archive: bool, scoped: bool, error: bool) -> Headless {
    let (width, height) = crate::support::DESKTOP;
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(width), px(height)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            archive,
            scoped,
            error,
        }))
    })
    .expect("start settings fixture")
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
