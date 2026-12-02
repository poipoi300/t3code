use futures::future::ready;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::sync::Mutex;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, shell},
    },
    types::{EnvironmentId, ThreadId},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

use super::*;
use crate::{
    state::nav::{Navigator, ThreadPanel},
    ui::toast::{Position, toast_provider},
};

static FIXTURE: Mutex<()> = Mutex::new(());

const SUBSCRIBE: &str = "scheduledTasks.subscribe";
const ENABLE: &str = "scheduledTasks.setEnabled";

#[component]
fn RowCallbacks() -> impl IntoElement {
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("alpha".into()),
    };
    let nav = Navigator::new(Route::Thread(key.clone()));
    provide_context(nav);
    let owner = TaskOwner::here();
    let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = FakeEnvironment::new("env", spawn.clone());
    server.set_permissions(&["orchestration:read", "orchestration:operate"]);
    server.set_shell(shell(&[("alpha", "Alpha"), ("beta", "Beta")]));
    server.register(SUBSCRIBE, CallKind::Stream);
    server.register(ENABLE, CallKind::Unary);
    let updates = server.stream_updates(SUBSCRIBE);
    let row = json!({
        "id":"daily", "title":"Daily summary", "prompt":"Summarize activity",
        "enabled":true, "schedule":{"type":"interval","everyMs":900000},
        "projectId":"project", "threadId":"alpha", "workspaceStrategy":{"type":"root"},
        "modelSelection":{"instanceId":"codex","model":"gpt-5.4"},
        "runtimeMode":"full-access", "interactionMode":"default", "createdBy":"user", "creationSource":"web",
        "createdAt":"2026-11-21T00:00:00Z", "updatedAt":"2026-11-21T00:00:00Z",
        "nextRunAt":null, "lastRunAt":null, "lastRunStatus":"never",
        "lastRunError":null, "runCount":0
    });
    let task: Rc<ScheduledTask> = Rc::new(serde_json::from_value(row.clone()).expect("task"));
    updates
        .unbounded_send(json!({"tasks":[row]}))
        .expect("initial task");
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn,
    );
    let pairing = client.pair(server.pairing());
    owner.spawn(async move {
        pairing.await.expect("pair");
    });
    let panel = Automations::new(Services::new(&client), key.clone());

    // Keep the original row for callbacks that may arrive after a stream update.
    for (shortcut, field, value) in [
        ("ctrl+shift+m", "threadId", "beta"),
        ("ctrl+shift+j", "projectId", "other"),
        ("ctrl+shift+k", "createdAt", "2026-11-22T00:00:00Z"),
    ] {
        let mut changed = row.clone();
        changed[field] = json!(value);
        let updates = updates.clone();
        on_key(shortcut, move |_| {
            updates
                .unbounded_send(json!({"tasks":[changed]}))
                .expect("replace task");
        });
    }
    let edit = task.clone();
    on_key("ctrl+shift+e", move |_| {
        panel.open_editor(Some(edit.clone()))
    });
    let pause = task.clone();
    on_key("ctrl+shift+p", move |_| {
        panel.act(
            pause.clone(),
            ScheduledTaskAction::SetEnabled {
                id: pause.id.clone(),
                enabled: false,
            },
            None,
        );
    });
    let captured = task.clone();
    let route_result = signal("");
    on_key("ctrl+shift+n", move |_| {
        let target = panel.target.get_untracked().expect("live thread target");
        let confirmation = panel.confirmation(
            ready(true).boxed_local(),
            panel.service.get(),
            target,
            task.clone(),
        );
        // The confirmation has resolved and the thread is still mounted beneath the new route.
        nav.open(Route::ThreadPanel(key.clone(), ThreadPanel::Diff));
        route_result.set(match confirmation.now_or_never() {
            Some(Err(ClientError::Cancelled)) => "Covered route refused",
            _ => "Covered route accepted",
        });
    });
    let requests = signal(0);
    on_key("ctrl+shift+u", move |_| {
        requests.set(server.calls(ENABLE).len())
    });
    toast_provider(
        view()
            .child(text(move || match panel.query.get().value {
                Some(snapshot) if panel.target.get().is_some() => {
                    let current = &snapshot.tasks[0];
                    if current.thread_id != captured.thread_id {
                        "Moved task received"
                    } else if current.project_id != captured.project_id {
                        "Project changed"
                    } else if current.created_at != captured.created_at {
                        "Task recreated"
                    } else {
                        "Live task ready"
                    }
                }
                _ => "",
            }))
            .child(text(move || {
                if panel.editor.get().is_some() {
                    "Editor opened"
                } else {
                    "Editor closed"
                }
            }))
            .child(text(move || route_result.get()))
            .child(text(move || format!("Toggle requests {}", requests.get()))),
        Position::TopRight,
    )
}

fn start() -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::of::<RowCallbacks>())
    })
    .expect("mount row callbacks");
    app.wait_for("Live task ready")
        .expect("task and target loaded");
    app
}

#[test]
fn stale_row_callbacks_cannot_open_an_editor_or_send_a_toggle() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    for (shortcut, changed) in [
        ("ctrl+shift+m", "Moved task received"),
        ("ctrl+shift+j", "Project changed"),
        ("ctrl+shift+k", "Task recreated"),
    ] {
        let mut app = start();
        app.press_key(shortcut).expect("replace task");
        app.wait_for(changed).expect("observe same-session update");
        app.press_key("ctrl+shift+e").expect("invoke stale edit");
        assert!(app.screen().shows("Editor closed"), "{changed}");
        app.press_key("ctrl+shift+p").expect("invoke stale toggle");
        app.wait_for("Connection or selection changed. Review and try again.")
            .expect("refuse stale row");
        app.press_key("ctrl+shift+u").expect("observe RPCs");
        assert!(app.screen().shows("Toggle requests 0"), "{changed}");
    }
}

#[test]
fn an_answer_from_a_covered_thread_cannot_authorize_deletion() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start();
    app.press_key("ctrl+shift+n")
        .expect("navigate after confirm");
    app.wait_for("Covered route refused")
        .expect("confirmation refused");
}
