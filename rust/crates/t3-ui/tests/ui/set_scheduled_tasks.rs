//! Settings task and archive screens against the paired client and headless NSH.

use futures::{FutureExt, channel::mpsc};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::{
    rc::Rc,
    time::{Duration, SystemTime},
};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{FakeEnvironment, shell as fixture_shell},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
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
const ROTATE: &str = "scheduledTasks.rotateWebhookToken";
const DELIVERIES: &str = "scheduledTasks.listWebhookDeliveries";
const DELIVERY: &str = "scheduledTasks.getWebhookDelivery";
const TITLES: &str = "orchestration.getThreadTitles";
const SEARCH: &str = "orchestration.searchThreads";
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

// Generated with parseWebhookFilterDrafts and JSON.stringify in the TS reference.
const TS_FILTERS: &str = r#"[{"path":"body.action","op":"equals","value":"  opened  "},{"path":"headers.x-event","op":"notEquals","value":""},{"path":"query.kind","op":"in","value":["pr","issue","pr"]},{"path":"body.ref","op":"startsWith","value":"refs/heads/"},{"path":"body.items.[].id","op":"exists"}]"#;
const WEBHOOK_PATH: &str = "/webhook/test-fixture-route";
const ROTATED_PATH: &str = "/webhook/test-fixture-rotated-route";
const FILTER_REASON: &str = "Filter 1 (body.action) did not match.";
const UNKNOWN_DELIVERY: &str = "Connection lost. The change may not have applied.";
const SESSION_CHANGED: &str = "Connection or selection changed. Review and try again.";

fn webhook_task(public: bool) -> Value {
    let mut row = task();
    row["schedule"] = json!({"type":"webhook","signature":null});
    row["webhook"] = json!({
        "path": if public { ROTATED_PATH } else { WEBHOOK_PATH },
        "url": public.then(|| format!("https://example.test{ROTATED_PATH}")),
        "hasSecret": false,
    });
    row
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
    ArchiveWithoutDeleteConfirmation,
    StandaloneArchiveWithoutDeleteConfirmation,
    TaskReconnect,
    SaveReconnect,
    CreateLost,
    CreateAcknowledged,
    RunLost,
    RotateLost,
    RotateReconnect,
    WebhookErrors,
    WebhookTaskGone,
    WebhookHeld,
    WebhookLive,
    WebhookAddressMissing,
    TaskRepair,
    TaskScheduleChange,
    TaskScopeChange,
    WorktreeBranch,
    DisabledProvider,
    ArchiveLiveChange,
    ReadOnly,
    BlockedWebhook,
    SignedWebhook,
    FixedTime,
    Once,
    OnceTwelveHour,
    OnceUnscheduled,
    OnceUnscheduledTwelveHour,
    OnceUnknownZone,
    Webhook,
    WebhookFilters,
    WebhookAddress,
    WebhookClipboardDenied,
    WebhookDeliveries,
    OlderDestinations,
    OlderBoundTask,
    EditableFocus,
    ThreadPanel,
    ThreadCreateEmpty,
    ThreadReadOnly,
    ThreadReconnect,
    ThreadCreateLost,
    ThreadCreateAcknowledged,
    ThreadEditLost,
    ThreadPauseLost,
    ThreadResumeLost,
    ThreadRunLost,
    ThreadDeleteLost,
    ThreadTaskMoved,
    ThreadTaskProjectChanged,
    ThreadTaskRecreated,
    ThreadCompactNavigation,
    ThreadTooltip,
}

impl Case {
    fn thread_panel(self) -> bool {
        matches!(
            self,
            Self::ThreadPanel
                | Self::ThreadCreateEmpty
                | Self::ThreadReadOnly
                | Self::ThreadReconnect
                | Self::ThreadCreateLost
                | Self::ThreadCreateAcknowledged
                | Self::ThreadEditLost
                | Self::ThreadPauseLost
                | Self::ThreadResumeLost
                | Self::ThreadRunLost
                | Self::ThreadDeleteLost
                | Self::ThreadTaskMoved
                | Self::ThreadTaskProjectChanged
                | Self::ThreadTaskRecreated
                | Self::ThreadCompactNavigation
                | Self::ThreadTooltip
        )
    }
}

fn thread_key(id: &str) -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId(id.into()),
    }
}

fn thread_tasks() -> Vec<Value> {
    let mut bound = task();
    bound["threadId"] = json!("alpha");
    bound["threadMode"] = json!("continue");
    let mut other = bound.clone();
    other["id"] = json!("other");
    other["threadId"] = json!("beta");
    other["title"] = json!("Beta reminder");
    let mut unbound = task();
    unbound["id"] = json!("unbound");
    unbound["title"] = json!("Project reminder");
    let mut webhook = bound.clone();
    webhook["id"] = json!("webhook");
    webhook["title"] = json!("Incoming webhook");
    webhook["schedule"] = json!({"type":"webhook","signature":null});
    let mut running = bound.clone();
    running["id"] = json!("running");
    running["title"] = json!("Running reminder");
    running["lastRunStatus"] = json!("running");
    vec![bound, other, unbound, webhook, running]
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
    let standalone_archive = matches!(
        props.case,
        Case::StandaloneArchive | Case::StandaloneArchiveWithoutDeleteConfirmation
    );
    let route = if props.case.thread_panel() {
        Route::Thread(thread_key("alpha"))
    } else if standalone_archive {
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
    if matches!(props.case, Case::ReadOnly | Case::ThreadReadOnly) {
        server.set_permissions(&["orchestration:read"]);
    } else if matches!(
        props.case,
        Case::WebhookHeld | Case::WebhookLive | Case::WebhookAddressMissing
    ) {
        server.set_permissions(&["orchestration:read", "orchestration:operate", "relay:read"]);
        server.set_hold_webhooks_while_offline(props.case != Case::WebhookLive);
    } else {
        server.set_permissions(&["orchestration:read", "orchestration:operate"]);
    }
    if matches!(
        props.case,
        Case::WebhookAddress | Case::WebhookClipboardDenied
    ) {
        server.script_clipboard_write(props.case == Case::WebhookAddress);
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
        let mut shell = if props.case.thread_panel() {
            fixture_shell(&[("alpha", "Alpha thread"), ("beta", "Beta thread")])
        } else {
            fixture_shell(&[])
        };
        if props.case == Case::OlderDestinations {
            shell["olderSettled"] =
                json!({"before":"2026-11-20T00:00:00Z","asOfSequence":1,"counts":[]});
            server.register(SEARCH, CallKind::Unary);
            let mut threads = fixture_shell(&[
                ("older", "Ólder destination"),
                ("wrong", "Ólder wrong project"),
            ])["threads"]
                .clone();
            threads[1]["projectId"] = json!("other");
            let reply = stored(Some(server.defer_reply(SEARCH)));
            on_key("ctrl+shift+t", move |_| {
                if let Some(reply) = reply.replace(None) {
                    let _ = reply.send(Ok(
                        json!({"matches":[],"snapshotSequence":1,"threads":threads}),
                    ));
                }
            });
        }
        if props.case == Case::OlderBoundTask {
            server.register(TITLES, CallKind::Unary);
            for _ in 0..2 {
                server.reply(TITLES, Ok(json!({"older":"Older destination"})));
            }
        }
        server.set_shell(shell);
        server.register(SUBSCRIBE, CallKind::Stream);
        for method in [UPSERT, ENABLE, RUN, DELETE, ROTATE] {
            server.register(method, CallKind::Unary);
        }
        if props.case == Case::WebhookDeliveries {
            server.register(DELIVERIES, CallKind::Unary);
            server.register(DELIVERY, CallKind::Unary);
            let mut entry = json!({
                "id":"delivery", "taskId":"daily", "receivedAt":"2026-11-21T00:00:00Z",
                "method":"POST", "contentType":null,"bodyBytes":7, "outcome":"filtered",
                "signatureVerified":true,"missingFields":["body.issue"],"error":FILTER_REASON
            });
            server.reply(DELIVERIES, Ok(json!({"deliveries":[entry]})));
            server.reply(DELIVERIES, Ok(json!({"deliveries":[]})));
            entry["query"] = json!("");
            entry["headers"] = json!({});
            entry["body"] = json!("");
            entry["bodyTruncated"] = json!(true);
            entry["renderedPrompt"] = Value::Null;
            server.reply(DELIVERY, Ok(json!({"delivery":entry})));
        }
        if props.case == Case::BlockedWebhook {
            server.edit_config(|config| {
                config["managedPolicy"] = json!({"organization":"Fixture policy","lockedSettings":[],"limits":{"webhookTasks":false}});
            });
        }
        if matches!(
            props.case,
            Case::DisabledProvider | Case::CreateLost | Case::CreateAcknowledged
        ) || props.case.thread_panel()
        {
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
                    provider("codex", props.case.thread_panel(), "gpt-5.4"),
                    provider("backup", true, "backup-model"),
                ]);
            });
        }
        if props.case == Case::ThreadCreateEmpty {
            server.edit_config(|config| {
                config["environment"]["capabilities"]["scheduledTaskThreadModes"] = json!(true);
            });
        }
        if matches!(
            props.case,
            Case::Once
                | Case::OnceTwelveHour
                | Case::OnceUnscheduled
                | Case::OnceUnscheduledTwelveHour
                | Case::OnceUnknownZone
        ) {
            server.edit_config(|config| {
                config["environment"]["capabilities"]["oneTimeSchedules"] = json!(true);
            });
        }
        let mut updated = if props.case.thread_panel() {
            thread_tasks().remove(0)
        } else {
            task()
        };
        updated["title"] = json!("Edited summary");
        if props.case == Case::WebhookErrors {
            let diagnostic = json!({
                "_tag":"ScheduledTaskError",
                "message":"Webhook fixture diagnostic https://example.test/webhook/private-fixture",
                "cause":{"message":"private fixture signing secret"}
            });
            for method in [UPSERT, ROTATE] {
                server.reply(method, Err(diagnostic.clone()));
            }
        }
        if props.case == Case::WebhookTaskGone {
            server.reply(
                UPSERT,
                Err(json!({
                    "_tag":"ScheduledTaskError","message":"Schedule task not found.",
                    "cause":{"message":"private fixture signing secret"}
                })),
            );
        }
        if let Some(method) = match props.case {
            Case::CreateLost | Case::ThreadCreateLost | Case::ThreadEditLost => Some(UPSERT),
            Case::ThreadPauseLost | Case::ThreadResumeLost => Some(ENABLE),
            Case::RunLost | Case::ThreadRunLost => Some(RUN),
            Case::ThreadDeleteLost => Some(DELETE),
            Case::RotateLost => Some(ROTATE),
            _ => None,
        } {
            let delayed = stored(server.defer_reply(method));
            let disconnect = server.clone();
            on_key("ctrl+shift+r", move |_| {
                delayed.with(|_| disconnect.disconnect_sockets());
            });
        }
        if props.case == Case::SaveReconnect {
            let delayed = stored(Some(server.defer_reply(UPSERT)));
            on_key("ctrl+shift+t", move |_| {
                if let Some(reply) = delayed.replace(None) {
                    let _ = reply.send(Ok(json!({"task":task()})));
                }
            });
        }
        if matches!(
            props.case,
            Case::CreateAcknowledged | Case::ThreadCreateAcknowledged
        ) {
            let mut created = updated.clone();
            created["id"] = json!("accepted-create");
            created["title"] = json!("New thread task");
            server.reply_then_disconnect(UPSERT, json!({"task":created}));
        }
        server.reply(UPSERT, Ok(json!({"task":updated})));
        server.reply(ROTATE, Ok(json!({"task":webhook_task(true)})));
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
    if props.case.thread_panel() {
        provide_context(t3_ui::theme::text_view_parts());
        provide_context(t3_ui::state::panels::Panels::new());
        t3_ui::app::provide_client_services(&client);
        let server = server.clone();
        on_key("ctrl+shift+j", move |_| {
            server.stream_snapshot(
                SUBSCRIBE,
                vec![json!({"tasks": thread_tasks(), "timeZone":"UTC"})],
            );
            nav.open(Route::Thread(thread_key("beta")));
        });
        if props.case == Case::ThreadCompactNavigation {
            on_key("ctrl+shift+k", move |_| {
                nav.open(Route::ThreadPanel(
                    thread_key("alpha"),
                    t3_ui::state::nav::ThreadPanel::Diff,
                ));
            });
            on_key("ctrl+shift+b", move |_| nav.back());
        }
    }
    let bindings = (props.case == Case::EditableFocus).then(|| {
        use t3_ui::keys::bindings::{Keybindings, bindings_host};

        let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
        provide_context(keys);
        super::sh_keys::register_editable_focus_probe(keys);
        bindings_host(keys)
    });
    let input = server.pairing();
    let primary_pairing = if matches!(
        props.case,
        Case::ArchiveWithoutDeleteConfirmation | Case::StandaloneArchiveWithoutDeleteConfirmation
    ) {
        let client = client.clone();
        async move {
            client
                .composer_preferences()
                .update(|prefs| prefs.confirm_thread_delete = false)
                .await
                .expect("disable delete confirmation");
            client.pair(input).await
        }
        .boxed_local()
    } else {
        client.pair(input)
    };
    let pairing_client = client.clone();
    let cloud_fixture = matches!(
        props.case,
        Case::WebhookHeld | Case::WebhookLive | Case::WebhookAddressMissing
    );
    spawn(
        async move {
            let id = primary_pairing.await.expect("pair the fixture");
            if cloud_fixture {
                pairing_client.supply_test_primary_route(&id);
            }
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
        Case::ArchiveReconnect
            | Case::StandaloneArchive
            | Case::TaskReconnect
            | Case::SaveReconnect
            | Case::RotateReconnect
            | Case::ThreadReconnect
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
                let tasks = match case {
                    Case::SaveReconnect => {
                        let mut row = task();
                        row["title"] = json!("Reconnected summary");
                        vec![row]
                    }
                    Case::RotateReconnect => vec![webhook_task(false)],
                    Case::ThreadReconnect => {
                        let mut rows = thread_tasks();
                        // A fresh session can own the exact same row. Keep it unchanged for the refusal.
                        rows[1]["threadId"] = json!("alpha");
                        rows[1]["title"] = json!("Replacement session");
                        rows
                    }
                    _ => vec![],
                };
                server.stream_snapshot(SUBSCRIBE, vec![json!({"tasks":tasks,"timeZone":"UTC"})]);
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
    let rotations = signal(0usize);
    let clipboard = signal(None::<&str>);
    let search_queries = signal(Vec::new());
    let refresh = server.clone();
    on_key("ctrl+shift+u", move |_| {
        let mut calls = [UPSERT, ENABLE, RUN, DELETE, DISPATCH].map(|method| refresh.calls(method));
        for save in &mut calls[0] {
            if let Some(signature) = save
                .pointer_mut("/schedule/signature")
                .and_then(Value::as_object_mut)
            {
                signature.remove("secret");
            }
        }
        let calls = serde_json::to_string(&calls).expect("serialize observed RPCs");
        rotations.set(refresh.calls(ROTATE).len());
        search_queries.set(refresh.calls(SEARCH));
        let writes = refresh.calls("clipboard.write");
        clipboard.set(writes.last().and_then(|url| {
            if url == &format!("https://server.test{WEBHOOK_PATH}") {
                Some("Copied local fixture URL")
            } else if url == &format!("https://example.test{ROTATED_PATH}") {
                Some("Copied public fixture URL")
            } else {
                None
            }
        }));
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
            .child(
                (props.case == Case::WebhookAddress)
                    .then(|| text(move || clipboard.get().unwrap_or_default())),
            )
            .child(
                matches!(
                    props.case,
                    Case::WebhookAddress | Case::RotateReconnect | Case::RotateLost
                )
                .then(|| text(move || format!("Rotation count {}", rotations.get()))),
            )
            .child(
                (props.case == Case::OlderDestinations)
                    .then(|| text(move || format!("Search calls {}", json!(search_queries.get())))),
            )
            .child(bindings)
            .child(if props.case == Case::ThreadCompactNavigation {
                nsh_base::nav_stack()
                    .flex_1()
                    .child(each(
                        move || nav.stack.get(),
                        |route: &Route| route.path(),
                        move |route, _| {
                            let page = match route.get_untracked() {
                                Route::Thread(key) => {
                                    t3_ui::screens::panel::thread_workspace(key).into_element()
                                }
                                Route::ThreadPanel(..) => {
                                    text("Compact route above Alpha").into_element()
                                }
                                _ => view().into_element(),
                            };
                            nsh_base::nav_page().child(page).header_visible(false)
                        },
                    ))
                    .into_element()
            } else if props.case.thread_panel() {
                dynamic(move || match nav.top() {
                    Route::Thread(key) => Some(untracked(|| {
                        t3_ui::screens::panel::thread_workspace(key).into_element()
                    })),
                    Route::Settings(SettingsPage::ScheduledTasks) => Some(untracked(|| {
                        server.stream_snapshot(
                            SUBSCRIBE,
                            vec![json!({"tasks": thread_tasks(), "timeZone":"UTC"})],
                        );
                        shell::screen_for(SettingsPage::ScheduledTasks, &client)
                    })),
                    _ => None,
                })
                .into_element()
            } else if standalone_archive {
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
    let mut rows = if case.thread_panel() {
        thread_tasks()
    } else {
        vec![task()]
    };
    let mut row = rows.remove(0);
    match case {
        Case::ThreadTaskMoved if step > 0 => {
            row["threadId"] = json!("beta");
        }
        Case::ThreadTaskProjectChanged if step > 0 => {
            row["projectId"] = json!("other");
        }
        Case::ThreadTaskRecreated if step > 0 => {
            row["createdAt"] = json!("2026-11-22T00:00:00.000Z");
        }
        Case::OlderBoundTask => {
            row["threadId"] = json!("older");
        }
        Case::ThreadResumeLost => {
            row["enabled"] = json!(false);
        }
        Case::BlockedWebhook | Case::Webhook => {
            row["schedule"] = json!({"type":"webhook","signature":null});
        }
        Case::WebhookFilters => {
            row["schedule"] = json!({"type":"webhook","signature":null,
                "filters":serde_json::from_str::<Value>(TS_FILTERS).expect("TS filter fixture")});
        }
        Case::WebhookAddress | Case::WebhookDeliveries => row = webhook_task(step > 0),
        Case::WebhookClipboardDenied => row = webhook_task(false),
        Case::RotateReconnect | Case::RotateLost | Case::WebhookErrors | Case::WebhookTaskGone => {
            row = webhook_task(false)
        }
        Case::WebhookHeld | Case::WebhookLive => row = webhook_task(true),
        Case::WebhookAddressMissing => row = webhook_task(false),
        Case::SignedWebhook => {
            row = webhook_task(false);
            row["schedule"]["signature"] =
                json!({"header":"x-hub-signature-256","encoding":"hex","prefix":"sha256="});
            row["webhook"]["hasSecret"] = json!(true);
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
        Case::Once | Case::OnceTwelveHour | Case::OnceUnknownZone => {
            row["schedule"] = json!({"type":"once","runAt":"2026-11-01T06:30:17.100Z"});
        }
        _ => {}
    }
    if step >= 1
        && !matches!(
            case,
            Case::WebhookAddress
                | Case::ThreadTaskMoved
                | Case::ThreadTaskProjectChanged
                | Case::ThreadTaskRecreated
        )
    {
        row["title"] = json!("Edited summary");
    }
    if step == 2 {
        row["enabled"] = json!(false);
    }
    if step >= 4 {
        row["lastRunStatus"] = json!("succeeded");
    }
    if step < 5 {
        rows.insert(0, row);
    }
    if case == Case::ThreadCreateEmpty {
        rows.retain(|row| row["threadId"] != "alpha");
    }
    updates
        .unbounded_send(json!({"tasks":rows,"timeZone":"Europe/London"}))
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
pub fn archive_without_delete_confirmation(standalone: bool) -> Headless {
    start_with(
        true,
        false,
        false,
        if standalone {
            Case::StandaloneArchiveWithoutDeleteConfirmation
        } else {
            Case::ArchiveWithoutDeleteConfirmation
        },
    )
}
pub fn live_change_archive_fixture() -> Headless {
    start_with(true, false, false, Case::ArchiveLiveChange)
}
fn start_with(archive: bool, scoped: bool, error: bool, case: Case) -> Headless {
    start_with_viewport(archive, scoped, error, case, crate::support::DESKTOP)
}

fn start_with_viewport(
    archive: bool,
    scoped: bool,
    error: bool,
    case: Case,
    (width, height): (f32, f32),
) -> Headless {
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
    if archive || case == Case::ThreadTooltip {
        config.environment.os = nsh_core::platform::Os::Linux;
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    if case == Case::OlderDestinations {
        config.clock = nsh_core::time::Clock::manual(SystemTime::UNIX_EPOCH);
    }
    if matches!(
        case,
        Case::Once
            | Case::OnceTwelveHour
            | Case::OnceUnscheduled
            | Case::OnceUnscheduledTwelveHour
            | Case::OnceUnknownZone
    ) {
        use nsh_core::platform::{HourCycle, TimeZone};
        let zone = if case == Case::OnceUnknownZone {
            "Future/Unknown"
        } else {
            "America/New_York"
        };
        config.environment.locale_settings.time_zone = TimeZone::parse(zone).expect("host zone");
        config.environment.locale_settings.hour_cycle =
            if matches!(case, Case::OnceUnscheduledTwelveHour | Case::OnceTwelveHour) {
                HourCycle::H12
            } else {
                HourCycle::H23
            };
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

/// ScheduledTasksSettings' signing secret: a password field whose placeholder says whether a
/// saved secret is kept, which an empty field keeps.
#[test]
fn the_signing_secret_field_says_whether_the_saved_secret_is_kept() {
    let mut app = edit_task(Case::Webhook);
    app.press("role:switch[Require signature]")
        .expect("require a signature");
    app.wait_for("label:Signing secret").expect("secret field");
    assert!(app.screen().matches("text:Shared secret").unwrap());
    assert!(!app.screen().matches("text:Unchanged").unwrap());

    let mut app = edit_task(Case::SignedWebhook);
    app.wait_for("label:Signing secret").expect("secret field");
    assert!(app.screen().matches("text:Unchanged").unwrap());
    app.press("role:button[Save task]").expect("save");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(
        saves[0]["schedule"]["signature"]["header"],
        "x-hub-signature-256"
    );
    assert!(
        saves[0]["schedule"]["signature"].get("secret").is_none(),
        "an empty field keeps the saved secret: {}",
        saves[0]["schedule"]
    );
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

fn replace_text(app: &mut Headless, field: &str, value: &str) {
    app.clear(field).expect("clear field");
    app.type_text(field, value).expect("enter field");
}

fn choose(app: &mut Headless, field: &str, option: &str) {
    app.press(&format!("role:combobox[{field}]"))
        .expect("open choices");
    app.press(&format!("role:option[{option}]"))
        .expect("choose option");
}

#[test]
fn date_only_once_schedule_is_rejected_before_saving() {
    let mut app = edit_task(Case::OnceUnscheduled);
    choose(&mut app, "Schedule", "Once");
    app.type_text("label:Run on", "2026-12-01")
        .expect("enter date without a time");
    assert!(
        !app.screen().texts().contains(&"00"),
        "an unset time looks like midnight"
    );
    app.type_text("label:Run time", "")
        .expect("focus the time without editing it");
    app.press("role:button[Save task]")
        .expect("validate the schedule");
    app.wait_for("Pick a date and time.")
        .expect("time is required");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert!(saves.is_empty(), "date-only schedule was saved");
}

#[test]
fn once_schedule_rejects_seconds_and_partial_time() {
    for time in ["1:2:3", "1:3", "1 :30", "12: 3"] {
        let mut app = edit_task(Case::OnceUnscheduled);
        choose(&mut app, "Schedule", "Once");
        app.type_text("label:Run on", "2026-12-01")
            .expect("enter date");
        app.type_text("label:Run time", time)
            .expect("enter malformed time");
        app.press("role:button[Save task]").expect("validate time");
        app.wait_for("Pick a date and time.")
            .unwrap_or_else(|error| panic!("{time}: {error}"));
        assert!(read_calls(&mut app)[0].is_empty());
    }
}

#[test]
fn fixed_time_rejects_signed_and_partial_numbers() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    for time in ["+9:+5", "1:3"] {
        let mut app = edit_task(Case::FixedTime);
        replace_text(&mut app, "label:Time of day", time);
        app.press("role:button[Save task]")
            .expect("validate fixed time");
        app.wait_for("Enter a time of day in HH:MM format.")
            .expect("invalid time rejected");
        assert!(read_calls(&mut app)[0].is_empty());
    }
}

#[test]
fn unset_once_time_uses_the_twelve_hour_locale() {
    for time in ["9:30 PM", "9:30PM", "\u{feff}9:30\u{202f}pM\u{feff}"] {
        let mut app = edit_task(Case::OnceUnscheduledTwelveHour);
        choose(&mut app, "Schedule", "Once");
        app.wait_for("text:h:mm AM/PM")
            .expect("show twelve-hour placeholder");
        app.type_text("label:Run on", "2026-12-01")
            .expect("enter date");
        app.type_text("label:Run time", time)
            .expect("enter local time");
        app.press("role:button[Save task]").expect("save time");
        let [saves, _, _, _, _] = read_calls(&mut app);
        assert_eq!(saves[0]["schedule"]["runAt"], "2026-12-02T02:30:00.000Z");
    }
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
    replace_text(&mut app, "label:Duplicate request key", "id={{body.id}}");

    app.press("role:button[Add filter]")
        .expect("insert a filter");
    for (path, message) in [
        (
            "wrong.event",
            "Webhook filter paths must start with body, headers, or query.",
        ),
        (
            "body.event",
            "Use a non-empty list of values without commas or surrounding whitespace.",
        ),
    ] {
        replace_text(&mut app, "label:Filter 1 path", path);
        choose(&mut app, "Filter 1 test", "is one of");
        replace_text(&mut app, "label:Filter 1 value", ", ,");
        app.press("role:button[Save task]")
            .expect("validate filter");
        app.wait_for(message).expect("invalid filter rejected");
        let [saves, _, _, _, _] = read_calls(&mut app);
        assert!(saves.is_empty(), "invalid webhook was saved");
    }
}

#[test]
fn structured_filters_match_typescript_json_and_omit_untouched_rows() {
    let mut app = edit_task(Case::Webhook);
    for (index, (path, op, value)) in [
        (" body.action ", "equals", "  opened  "),
        ("headers.x-event", "does not equal", ""),
        ("query.kind", "is one of", " pr, , issue ,pr"),
        ("body.ref", "starts with", "refs/heads/"),
        ("body.items.[].id", "exists", "ignored"),
    ]
    .into_iter()
    .enumerate()
    {
        let index = index + 1;
        app.press("role:button[Add filter]").expect("add filter");
        app.type_text(&format!("label:Filter {index} path"), path)
            .expect("set path");
        app.type_text(&format!("label:Filter {index} value"), value)
            .expect("set value");
        choose(&mut app, &format!("Filter {index} test"), op);
    }
    app.press("role:button[Add filter]")
        .expect("add an extra filter");
    app.press("role:button[Remove filter 6]")
        .expect("remove extra filter");
    app.press("role:button[Save task]").expect("save filters");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["schedule"]["filters"].to_string(), TS_FILTERS);

    let mut app = edit_task(Case::WebhookFilters);
    assert_eq!(
        app.screen().input_text("label:Filter 3 value"),
        Ok(Some("pr, issue, pr"))
    );
    assert!(
        !app.screen()
            .matches("label:Filter 5 value")
            .expect("filter value selector")
    );
    app.press("role:button[Save task]")
        .expect("save untouched filters");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert!(saves[0]["schedule"].get("filters").is_none());
}

#[test]
fn copy_uses_current_webhook_address() {
    let mut app = edit_task(Case::WebhookAddress);
    app.press("role:button[Copy]")
        .expect("copy paired route URL");
    app.wait_for("Copied").expect("show copy feedback");
    read_calls(&mut app);
    assert!(app.screen().shows("Copied local fixture URL"));
    app.press_key("ctrl+shift+y")
        .expect("publish current public URL");
    app.press("role:button[Copy]").expect("copy public URL");
    read_calls(&mut app);
    assert!(app.screen().shows("Copied public fixture URL"));
}

#[test]
fn failed_webhook_copy_reports_the_failure() {
    let mut app = edit_task(Case::WebhookClipboardDenied);
    app.press("role:button[Copy]").expect("try to copy the URL");
    app.wait_for("Failed to copy webhook URL to the clipboard.")
        .expect("show clipboard failure");
    assert!(!app.screen().shows("Copied"));
    assert!(!app.screen().shows("private fixture clipboard diagnostic"));
}

#[test]
fn rotate_requires_confirmation_and_uses_the_live_stream() {
    let mut app = edit_task(Case::WebhookAddress);
    app.press("role:button[Rotate]").expect("request rotation");
    app.wait_for("Rotate this webhook URL?")
        .expect("destructive confirmation");
    assert!(app.screen().shows("The current URL stops working."));
    app.press("role:alertdialog >> role:button[Cancel]")
        .expect("decline");
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 0"));
    app.press("role:button[Rotate]")
        .expect("request rotation again");
    app.press("role:button[Confirm]").expect("approve rotation");
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 1"));
    assert!(app.screen().shows("Waiting for the updated URL."));
    app.press_key("ctrl+shift+y")
        .expect("publish the rotated endpoint");
    app.press("role:button[Copy]").expect("copy after rotation");
    read_calls(&mut app);
    assert!(app.screen().shows("Copied public fixture URL"));
}

#[test]
fn reconnect_cancels_pending_webhook_rotation() {
    let mut app = edit_task(Case::RotateReconnect);
    app.press("role:button[Rotate]").expect("request rotation");
    app.press_key("ctrl+shift+r")
        .expect("reconnect while confirming");
    app.press("role:button[Confirm]")
        .expect("answer stale confirmation");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("explain refused rotation");
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 0"));
}

#[test]
fn a_replaced_endpoint_cancels_rotation_in_the_same_session() {
    let mut app = edit_task(Case::WebhookAddress);
    app.press("role:button[Rotate]").expect("request rotation");
    app.press_key("ctrl+shift+y")
        .expect("change only the endpoint");
    app.press("role:button[Confirm]")
        .expect("answer stale confirmation");
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 0"));
    app.wait_for(SESSION_CHANGED)
        .expect("explain refused rotation");
}

fn assert_webhook_error_is_redacted(app: &Headless) {
    assert!(
        !app.screen().texts().iter().any(|text| {
            text.contains("private-fixture") || text.contains("private fixture signing secret")
        }),
        "webhook error exposed a secret"
    );
}

#[test]
fn webhook_save_error_hides_secrets() {
    let mut app = edit_task(Case::WebhookErrors);
    app.press("role:button[Save task]").expect("save webhook");
    app.wait_for("Could not save scheduled task")
        .expect("show save error");
    assert_webhook_error_is_redacted(&app);
}

#[test]
fn webhook_save_error_explains_a_missing_task() {
    let mut app = edit_task(Case::WebhookTaskGone);
    app.press("role:button[Save task]").expect("save webhook");
    app.wait_for("Schedule task not found.")
        .expect("show the reason");
    assert_webhook_error_is_redacted(&app);
}

#[test]
fn public_webhooks_show_the_primary_environments_offline_delivery_mode() {
    for (case, message) in [
        (
            Case::WebhookHeld,
            "Held for up to 24 hours while this environment is offline.",
        ),
        (
            Case::WebhookLive,
            "Forwarded live. Requests fail while this environment is offline.",
        ),
    ] {
        let mut app = edit_task(case);
        app.wait_for(message).expect("show offline delivery mode");
        assert_eq!(
            app.screen()
                .matches("role:button[Change in Sharing & access]"),
            Ok(true)
        );
    }
}

#[test]
fn a_webhook_without_a_url_hides_the_delivery_mode() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = edit_task(Case::WebhookAddressMissing);
    app.wait_for("Webhook URL").expect("endpoint controls");
    assert_eq!(
        app.screen()
            .matches("role:button[Change in Sharing & access]"),
        Ok(false)
    );
}

#[test]
fn webhook_rotate_error_hides_secrets() {
    let mut app = edit_task(Case::WebhookErrors);
    app.press("role:button[Rotate]").expect("request rotation");
    app.press("role:button[Confirm]").expect("confirm rotation");
    app.wait_for("Could not rotate webhook URL")
        .expect("show rotation error");
    assert_webhook_error_is_redacted(&app);
}

fn assert_lost_reply(app: &mut Headless) {
    app.press_key("ctrl+shift+r")
        .expect("drop transport after receiving request");
    app.wait_for(UNKNOWN_DELIVERY)
        .expect("show uncertain delivery");
    assert!(!app.screen().shows(SESSION_CHANGED));
}

#[test]
fn a_lost_create_reply_keeps_the_draft_without_replaying() {
    let mut app = start_with(false, false, false, Case::CreateLost);
    app.wait_for("Loading scheduled tasks")
        .expect("open task stream");
    app.press_key("ctrl+shift+y")
        .expect("publish initial tasks");
    app.press("role:button[New task]").expect("open new task");
    app.type_text("label:Title", "Create once")
        .expect("enter title");
    app.type_text("label:Prompt", "Summarize activity")
        .expect("enter prompt");
    app.press("role:button[Save task]").expect("create task");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1, "on screen: {:?}", app.screen().texts());
    assert!(saves[0].get("id").is_none());
    assert_lost_reply(&mut app);
    assert_eq!(
        app.screen().input_text("label:Title"),
        Ok(Some("Create once"))
    );
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
}

#[test]
fn a_create_reply_followed_by_disconnect_closes_the_settings_editor() {
    let mut app = start_with(false, false, false, Case::CreateAcknowledged);
    app.wait_for("Loading scheduled tasks")
        .expect("open task stream");
    app.press_key("ctrl+shift+y")
        .expect("publish initial tasks");
    assert_create_acknowledgement(&mut app);
}

#[test]
fn a_lost_run_now_reply_reports_uncertain_delivery() {
    let mut app = start_with(false, false, false, Case::RunLost);
    app.wait_for("Loading scheduled tasks")
        .expect("open task stream");
    app.press_key("ctrl+shift+y")
        .expect("publish initial tasks");
    app.press("role:button[Run now Daily summary]")
        .expect("request run");
    app.press("role:button[Confirm]").expect("confirm run");
    let [_, _, runs, _, _] = read_calls(&mut app);
    assert_eq!(runs.len(), 1);
    assert_lost_reply(&mut app);
    let [_, _, runs, _, _] = read_calls(&mut app);
    assert_eq!(runs.len(), 1);
}

#[test]
fn a_lost_rotate_reply_reports_uncertain_delivery() {
    let mut app = edit_task(Case::RotateLost);
    app.press("role:button[Rotate]").expect("request rotation");
    app.press("role:button[Confirm]").expect("confirm rotation");
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 1"));
    assert_lost_reply(&mut app);
    read_calls(&mut app);
    assert!(app.screen().shows("Rotation count 1"));
}

#[test]
fn saved_webhook_url_is_unavailable_while_disconnected() {
    let mut app = edit_task(Case::RotateLost);
    app.press_key("ctrl+shift+r").expect("drop transport");
    app.wait_for("Reconnect this environment before saving.")
        .expect("editor is disconnected");
    assert!(!app.screen().shows("The URL appears after you save."));
    app.wait_for("The webhook URL is unavailable in this connection.")
        .expect("explain why the saved URL is unavailable");
}

#[test]
fn webhook_delivery_history_opens_details_and_refreshes() {
    let mut app = start_with(false, false, false, Case::WebhookDeliveries);
    app.wait_for("Loading scheduled tasks")
        .expect("open task stream");
    app.press_key("ctrl+shift+y").expect("publish webhook task");
    app.press("role:button[Deliveries for Daily summary]")
        .expect("open deliveries");
    let row = format!(
        "role:button[Filtered · POST · 2026-11-21T00:00:00Z · {FILTER_REASON} · 1 empty placeholder]"
    );
    app.wait_for(&row)
        .expect("show the filtered request and its reason");
    assert!(app.screen().shows(FILTER_REASON));
    app.press(&row).expect("inspect delivery");
    app.wait_for("Body (truncated)")
        .expect("show delivery details");
    assert!(app.screen().shows(FILTER_REASON));
    assert!(app.screen().shows("No run was started for this request."));
    assert!(app.screen().shows("(empty)"));
    app.press("role:button[Back]").expect("back to history");
    app.press("role:button[Refresh]")
        .expect("refresh deliveries");
    app.wait_for("No requests yet.")
        .expect("show refreshed history");
    app.press("role:button[Done]").expect("close history");
}

#[test]
fn reopening_an_older_bound_task_loads_its_thread_title() {
    let mut app = edit_task(Case::OlderBoundTask);
    app.wait_for("Older destination")
        .expect("resolve omitted thread title");
    app.press("role:button[Cancel]").expect("close editor");
    app.press("role:button[Edit Daily summary]")
        .expect("reopen saved task");
    app.wait_for("Older destination")
        .expect("resolve the title on reopen");
}

#[test]
fn older_destination_search_limits_results_to_the_task_project() {
    let mut app = edit_task(Case::OlderDestinations);
    app.type_text("label:Search threads", "Ó")
        .expect("enter one character");
    app.fast_forward(Duration::from_millis(120))
        .expect("advance debounce clock");
    read_calls(&mut app);
    assert!(app.screen().shows("Search calls []"));
    app.press_keys(&["l", "d", "e", "r"])
        .expect("enter remaining title");
    read_calls(&mut app);
    assert!(app.screen().shows("Search calls []"));
    app.fast_forward(Duration::from_millis(120))
        .expect("advance debounce clock");
    read_calls(&mut app);
    assert!(
        app.screen().texts().iter().any(|text| {
            text.strip_prefix("Search calls ")
                .and_then(|calls| serde_json::from_str::<Vec<Value>>(calls).ok())
                .is_some_and(|calls| calls.len() == 1 && calls[0]["query"] == "Ólder")
        }),
        "only the full query should reach the server"
    );
    app.press("role:combobox[Destination]")
        .expect("open destinations");
    assert!(
        !app.screen()
            .matches("role:option[Ólder destination]")
            .expect("destination selector")
    );
    app.press_key("ctrl+shift+t")
        .expect("release remote search results");
    app.wait_for("role:option[Ólder destination]")
        .expect("load older thread");
    assert!(
        !app.screen()
            .matches("role:option[Ólder wrong project]")
            .expect("project option selector")
    );
    app.press_key("Escape").expect("close destination choices");
    replace_text(&mut app, "label:Search threads", "Òlder d");
    app.press("role:combobox[Destination]")
        .expect("open choices before debounce");
    assert_eq!(
        app.screen().matches("role:option[Ólder destination]"),
        Ok(true),
        "retain results for a related query during debounce",
    );
    app.press_key("Escape").expect("close destination choices");
    replace_text(&mut app, "label:Search threads", "Òld");
    app.press("role:combobox[Destination]")
        .expect("show the wider search before debounce");
    assert_eq!(
        app.screen().matches("role:option[Ólder destination]"),
        Ok(true),
        "retain results when backspacing the settled query",
    );
    app.press("role:option[Ólder destination]")
        .expect("use older thread");
    app.clear("label:Search threads").expect("clear the search");
    app.wait_for("Ólder destination")
        .expect("keep the selected title");
    let long_query = "x".repeat(201);
    let mut paste = nsh_core::PasteEvent::default();
    paste.text = long_query;
    app.paste("label:Search threads", &paste)
        .expect("paste a long query");
    app.fast_forward(Duration::from_millis(120))
        .expect("advance debounce clock");
    read_calls(&mut app);
    assert!(
        app.screen().texts().iter().any(|text| {
            text.strip_prefix("Search calls ")
                .and_then(|calls| serde_json::from_str::<Vec<Value>>(calls).ok())
                .and_then(|calls| calls.last().cloned())
                .is_some_and(|call| call["query"] == "x".repeat(200))
        }),
        "cap the pasted query at 200 characters"
    );
    app.press("role:button[Save task]")
        .expect("save destination");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["threadId"], "older");
}

#[test]
fn older_destination_search_drops_results_for_empty_folded_queries() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    const EMPTY_FOLDED: &str = r#""""#;
    assert!(t3_client::view_logic::shell::search::fold_query(EMPTY_FOLDED).is_empty());
    for (previous, current) in [("Older", EMPTY_FOLDED), (EMPTY_FOLDED, "Older")] {
        let mut app = edit_task(Case::OlderDestinations);
        let search = "label:Search threads";
        replace_text(&mut app, search, previous);
        app.fast_forward(Duration::from_millis(120))
            .expect("start older search");
        app.press_key("ctrl+shift+t").expect("settle search");
        app.press("role:combobox[Destination]")
            .expect("inspect settled results");
        assert_eq!(
            app.screen().matches("role:option[Ólder destination]"),
            Ok(previous == "Older")
        );
        app.press_key("Escape").expect("close destination choices");
        replace_text(&mut app, search, current);
        app.press("role:combobox[Destination]")
            .expect("inspect results before debounce");
        assert_eq!(
            app.screen().matches("role:option[Ólder destination]"),
            Ok(false),
            "do not retain results for {previous:?} → {current:?}",
        );
    }
}

#[test]
fn reconnect_during_sent_save_reports_uncertainty_without_replaying() {
    let mut app = edit_task(Case::SaveReconnect);
    replace_text(&mut app, "label:Title", "Keep my edit");
    app.press("role:button[Save task]")
        .expect("send first save");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    app.press_key("ctrl+shift+r")
        .expect("reconnect during save");
    app.wait_for(UNKNOWN_DELIVERY)
        .expect("explain that the dispatched edit may have applied");
    assert!(!app.screen().shows(SESSION_CHANGED));
    app.press_key("ctrl+shift+t")
        .expect("release the old response");
    app.wait_for("Reconnected summary")
        .expect("replacement task stream");
    assert_eq!(
        app.screen().input_text("label:Title"),
        Ok(Some("Keep my edit"))
    );
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1, "reconnect must not replay the first save");
    app.press("role:button[Save task]")
        .expect("retry explicitly");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 2);
    assert_eq!(saves[1]["title"], "Keep my edit");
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

fn enter_clock_digits(app: &mut Headless, [first, second]: [&str; 2], after_first: &str) {
    app.press_key(first).expect("enter first clock digit");
    // The segmented field reformats the native input after a digit. Wait
    // for that correction so the next key edits the current text.
    app.wait_until(
        "clock reformats the first digit",
        nsh_testing::WAIT,
        |screen| screen.input_text("label:Run time") == Ok(Some(after_first)),
    )
    .expect("the first clock digit is displayed");
    app.press_key(second).expect("enter second clock digit");
}

#[test]
fn once_rejects_invalid_dates_and_skipped_clock_times() {
    let mut app = edit_task(Case::Once);
    for (date, message) in [
        ("2026-02-31", "Pick a date and time."),
        ("2026-02-01T01:30", "Pick a date and time."),
        ("2026-03-08", "That time does not exist in your time zone."),
    ] {
        replace_text(&mut app, "label:Run on", date);
        if date == "2026-03-08" {
            app.press("text:01").expect("focus the clock hour");
            enter_clock_digits(&mut app, ["0", "2"], "00:30");
        }
        app.press("role:button[Save task]").expect("validate time");
        app.wait_for(message).expect("show invalid date error");
        let [saves, _, _, _, _] = read_calls(&mut app);
        assert!(saves.is_empty(), "invalid date reached the server");
    }
}

#[test]
fn once_calendar_and_clock_use_host_zone_and_keep_the_saved_fold() {
    let mut app = edit_task(Case::Once);
    assert_eq!(
        app.screen().input_text("label:Run on"),
        Ok(Some("2026-11-01"))
    );
    app.press("role:button[Choose date]")
        .expect("open the calendar");
    app.wait_for("November 2026").expect("show saved month");
    app.press("label:Sunday, November 1, 2026, selected")
        .expect("pick the saved day");
    app.press("text:30").expect("focus the minute");
    enter_clock_digits(&mut app, ["3", "5"], "01:03");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:35:00.000Z");

    let mut app = edit_task(Case::Once);
    app.press("role:button[Save task]")
        .expect("save original time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:30:17.100Z");
}

fn open_the_saved_minute(app: &mut Headless) {
    app.press("role:button[Choose date]")
        .expect("open the calendar");
    app.wait_for("November 2026").expect("show saved month");
    app.press("label:Sunday, November 1, 2026, selected")
        .expect("pick the saved day");
    app.press("text:30").expect("focus the minute");
}

/// Replays what GTK (nsh-platform-linux text_input.rs) sends when the second digit is
/// typed after the engine reported the first digit but before the engine's corrected
/// value reached the widget: GTK counts the edit (count 2), drops the engine's value
/// tagged with count 1 as stale, and reports its own text, which still holds the first
/// digit as typed. NSH's clock field then compares against its corrected text
/// (time_field.rs) and saves minute 05 instead of 35.
#[test]
#[ignore = "NSH clock-field race, ledger follow-up NSH-TIME-1"]
fn a_second_minute_digit_typed_before_the_correction_lands_keeps_both_digits() {
    let mut app = edit_task(Case::Once);
    open_the_saved_minute(&mut app);
    let field = app
        .screen()
        .id("label:Run time")
        .expect("native clock input");
    let native_after_first = "01:303".to_owned(); // "01:30" + typed "3", count 1
    app.press_key("3")
        .expect("first digit through the production input path");
    assert_eq!(app.screen().input_text("label:Run time"), Ok(Some("01:03")));
    app.engine().control().dispatch_event(
        field,
        nsh_core::EventKind::ChangeText,
        nsh_core::EventPayload::Text {
            text: format!("{native_after_first}5"),
            count: 2,
        },
    );
    app.wait_until("settled", nsh_testing::WAIT, |_| true)
        .expect("settle");
    let shown = app
        .screen()
        .input_text("label:Run time")
        .map(|t| t.map(str::to_owned));
    eprintln!("GTK-stale second digit -> field shows {shown:?}");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:35:00.000Z");
}

/// Both digits coalesced into one GTK idle report (count 2, no intermediate report)
/// take the minute to 35.
#[test]
fn two_minute_digits_in_one_native_report_set_the_minute() {
    let mut app = edit_task(Case::Once);
    open_the_saved_minute(&mut app);
    let field = app
        .screen()
        .id("label:Run time")
        .expect("native clock input");
    app.engine().control().dispatch_event(
        field,
        nsh_core::EventKind::ChangeText,
        nsh_core::EventPayload::Text {
            text: "01:3035".into(),
            count: 2,
        },
    );
    app.wait_for("text:35").expect("minute 35");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:35:00.000Z");
}

#[test]
fn a_saved_once_schedule_keeps_its_instant_in_a_twelve_hour_locale() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = edit_task(Case::OnceTwelveHour);
    app.press("role:button[Save task]")
        .expect("save the unchanged schedule");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T06:30:17.100Z");
}

#[test]
fn calendar_can_pick_a_different_day() {
    let mut app = edit_task(Case::Once);
    app.press("role:button[Choose date]")
        .expect("open the calendar");
    app.press("label:Monday, November 2, 2026")
        .expect("pick a different day");
    assert_eq!(
        app.screen().input_text("label:Run on"),
        Ok(Some("2026-11-02"))
    );
    app.press("role:button[Save task]")
        .expect("save picked date");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-02T06:30:00.000Z");
}

#[test]
fn a_new_one_time_schedule_chooses_the_earlier_repeated_hour() {
    let mut app = edit_task(Case::OnceUnscheduled);
    choose(&mut app, "Schedule", "Once");
    app.type_text("label:Run on", "2026-11-01")
        .expect("date in the repeated hour");
    app.type_text("label:Run time", "01:30")
        .expect("set the clock");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-11-01T05:30:00.000Z");
}

#[test]
fn a_new_one_time_schedule_accepts_explicit_midnight() {
    let mut app = edit_task(Case::OnceUnscheduled);
    choose(&mut app, "Schedule", "Once");
    app.type_text("label:Run on", "2026-12-01")
        .expect("enter date");
    app.type_text("label:Run time", "invalid")
        .expect("enter invalid time");
    choose(&mut app, "Schedule", "Interval");
    choose(&mut app, "Schedule", "Once");
    assert_eq!(
        app.screen().input_text("label:Run time"),
        Ok(Some("invalid"))
    );
    replace_text(&mut app, "label:Run time", "00:00");
    app.press("role:button[Save task]").expect("save time");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves[0]["schedule"]["runAt"], "2026-12-01T05:00:00.000Z");
}

#[test]
fn an_unknown_device_zone_displays_the_utc_fallback() {
    let app = edit_task(Case::OnceUnknownZone);
    assert!(app.screen().texts().contains(&"UTC"));
    assert!(!app.screen().shows("Future/Unknown"));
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

fn thread_panel(case: Case, window: (f32, f32)) -> Headless {
    let mut app = loading_thread_panel(case, window);
    app.press_key("ctrl+shift+y").expect("publish task frame");
    app.wait_for(if case == Case::ThreadCreateEmpty {
        "No automations for this thread"
    } else {
        "Daily summary"
    })
    .expect("thread automation list");
    app
}

fn loading_thread_panel(case: Case, window: (f32, f32)) -> Headless {
    let mut app = start_with_viewport(false, false, false, case, window);
    app.wait_for("Alpha thread").expect("active thread loaded");
    if !app.screen().shows("Loading automations") {
        app.press("role:button[Toggle thread details panel]")
            .expect("open details");
    }
    app.wait_for("Loading automations")
        .expect("task stream opened");
    app
}

#[test]
fn thread_automations_list_and_switch_scope() {
    let mut app = thread_panel(Case::ThreadPanel, crate::support::DESKTOP);
    assert!(!app.screen().shows("Beta reminder"));
    assert!(!app.screen().shows("Project reminder"));
    assert!(app.screen().shows("Incoming webhook"));
    assert_eq!(
        app.screen()
            .matches("role:button[Run Incoming webhook now]"),
        Ok(false)
    );
    assert_eq!(
        app.screen()
            .enabled("role:button[Run Running reminder now]"),
        Ok(false)
    );

    switch_to_beta(&mut app);
}

fn switch_to_beta(app: &mut Headless) {
    app.press_key("ctrl+shift+j").expect("switch to beta");
    app.wait_for("Beta thread").expect("new thread header");
    assert!(!app.screen().shows("Daily summary"));
    if !app
        .screen()
        .matches("id:thread-automations")
        .expect("check details")
    {
        app.press("role:button[Toggle thread details panel]")
            .expect("open beta details");
    }
    app.wait_for("Beta reminder")
        .expect("new thread automation");
    assert!(!app.screen().shows("Daily summary"));
    assert!(!app.screen().shows("Project reminder"));
}

#[test]
fn switching_threads_while_automations_load_shows_the_new_threads_list() {
    let mut app = loading_thread_panel(Case::ThreadPanel, crate::support::DESKTOP);
    switch_to_beta(&mut app);
}

#[test]
fn thread_automations_show_the_full_schedule_on_hover() {
    let mut app = thread_panel(Case::ThreadTooltip, crate::support::DESKTOP);
    app.hover("text:Daily summary")
        .expect("hover automation summary");
    app.wait_until(
        "full title and schedule in the tooltip",
        nsh_testing::WAIT,
        |screen| {
            let texts = screen.texts();
            texts
                .iter()
                .filter(|text| **text == "Daily summary")
                .count()
                == 2
                && texts
                    .iter()
                    .filter(|text| **text == "Every 15 min · Not scheduled")
                    .count()
                    >= 2
        },
    )
    .expect("show the untruncated summary");
}

#[test]
fn thread_automations_create_from_compact_details_with_a_fixed_destination() {
    let mut app = thread_panel(Case::ThreadCreateEmpty, crate::support::PHONE);
    app.press("role:button[New task]").expect("open editor");
    for label in ["Runs on", "Project"] {
        assert_eq!(
            app.screen().enabled(&format!("role:combobox[{label}]")),
            Ok(false),
            "{label} is locked to the thread"
        );
    }
    assert!(
        app.screen()
            .shows("Each run uses this thread's workspace and model.")
    );
    assert_eq!(
        app.screen().matches("role:combobox[Destination thread]"),
        Ok(false)
    );
    assert_eq!(app.screen().matches("label:Search threads"), Ok(false));
    app.press("role:combobox[Destination]")
        .expect("open destination modes");
    assert_eq!(
        app.screen().matches("role:option[New thread each run]"),
        Ok(false)
    );
    app.press("role:option[One thread, fresh session each run]")
        .expect("choose fresh session in the fixed thread");
    fill_and_save_new_task(&mut app);
    app.wait_for_gone("role:button[Save task]", nsh_testing::WAIT)
        .expect("new task saved");
    let [saves, _, _, _, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["title"], "New thread task");
    assert_eq!(saves[0]["projectId"], "project");
    assert_eq!(saves[0]["threadId"], "alpha");
    assert_eq!(saves[0]["threadMode"], "fresh_session");
    assert!(saves[0].get("id").is_none());
}

fn create_thread_task(app: &mut Headless) {
    app.press("role:button[New task]").expect("open editor");
    fill_and_save_new_task(app);
}

fn fill_and_save_new_task(app: &mut Headless) {
    app.type_text("label:Title", "New thread task")
        .expect("enter title");
    app.type_text("label:Prompt", "Summarize this thread")
        .expect("enter prompt");
    app.press("role:button[Save task]").expect("save new task");
}

fn assert_create_acknowledgement(app: &mut Headless) {
    create_thread_task(app);
    app.wait_for_gone("role:button[Save task]", nsh_testing::WAIT)
        .expect("acknowledged create closes the draft even after the transport drops");
    assert!(!app.screen().shows(SESSION_CHANGED));
    assert!(!app.screen().shows(UNKNOWN_DELIVERY));
    let [saves, _, _, _, _] = read_calls(app);
    assert_eq!(saves.len(), 1);
    assert!(saves[0].get("id").is_none());
}

#[test]
fn thread_automations_create_reply_followed_by_disconnect_closes_the_editor() {
    let mut app = thread_panel(Case::ThreadCreateAcknowledged, crate::support::DESKTOP);
    assert_create_acknowledgement(&mut app);
}

#[test]
fn thread_automations_edit_toggle_run_and_delete() {
    let mut app = thread_panel(Case::ThreadPanel, crate::support::DESKTOP);
    app.press("role:button[Edit Daily summary]")
        .expect("open editor");
    app.clear("label:Title").expect("clear title");
    app.type_text("label:Title", "Edited summary")
        .expect("edit title");
    app.press("role:button[Save task]").expect("save edit");
    app.wait_for_gone("role:button[Save task]", nsh_testing::WAIT)
        .expect("editor closed");
    app.press_key("ctrl+shift+y").expect("publish edit");
    app.wait_for("Edited summary").expect("live edit");

    app.press("role:switch[Pause Edited summary]")
        .expect("pause");
    app.press_key("ctrl+shift+y").expect("publish pause");
    app.wait_for("Every 15 min · Paused").expect("paused state");
    app.press("role:switch[Resume Edited summary]")
        .expect("resume");
    app.press_key("ctrl+shift+y").expect("publish resume");

    app.press("role:button[Run Edited summary now]")
        .expect("run");
    app.press_key("ctrl+shift+y").expect("publish run");
    app.wait_for("Every 15 min · Not scheduled · Succeeded")
        .expect("run status");
    app.press("role:button[Delete Edited summary]")
        .expect("request deletion");
    app.press("role:button[Confirm]").expect("confirm deletion");
    app.press_key("ctrl+shift+y").expect("publish deletion");
    app.wait_for_gone("Edited summary", nsh_testing::WAIT)
        .expect("live deletion");

    let [saves, enabled, runs, deletes, _] = read_calls(&mut app);
    assert_eq!(saves.len(), 1);
    assert_eq!(saves[0]["id"], "daily");
    assert_eq!(saves[0]["requireExisting"], true);
    assert_eq!(saves[0]["title"], "Edited summary");
    assert_eq!(saves[0]["threadId"], "alpha");
    assert_eq!(
        enabled,
        vec![
            json!({"id":"daily","enabled":false}),
            json!({"id":"daily","enabled":true})
        ]
    );
    assert_eq!(runs, vec![json!({"id":"daily"})]);
    assert_eq!(deletes, vec![json!({"id":"daily"})]);
}

#[test]
fn thread_automations_refuse_stale_confirmation() {
    let mut app = thread_panel(Case::ThreadReconnect, crate::support::DESKTOP);
    app.press("role:button[Delete Daily summary]")
        .expect("request deletion");
    app.wait_for("role:button[Confirm]")
        .expect("confirmation open");
    app.press_key("ctrl+shift+r").expect("reconnect");
    app.wait_for("Replacement session")
        .expect("replacement stream");
    app.press("role:button[Confirm]")
        .expect("confirm stale deletion");
    app.wait_for(SESSION_CHANGED).expect("session refusal");
    assert!(read_calls(&mut app)[3].is_empty());
}

#[test]
fn thread_automations_refuse_a_draft_from_another_session() {
    let mut app = thread_panel(Case::ThreadReconnect, crate::support::DESKTOP);
    app.press("role:button[New task]").expect("open editor");
    app.type_text("label:Title", "Stale draft")
        .expect("enter title");
    app.type_text("label:Prompt", "Summarize this thread")
        .expect("enter prompt");
    app.press_key("ctrl+shift+r").expect("reconnect");
    app.wait_for("Replacement session")
        .expect("replacement stream");
    app.press("role:button[Save task]")
        .expect("attempt stale save");
    app.wait_for(SESSION_CHANGED).expect("session refusal");
    assert!(read_calls(&mut app)[0].is_empty());
}

#[test]
fn thread_automations_refuse_an_edit_from_another_session() {
    let mut app = thread_panel(Case::ThreadReconnect, crate::support::DESKTOP);
    app.press("role:button[Edit Daily summary]")
        .expect("open editor");
    replace_text(&mut app, "label:Title", "Keep my edit");
    app.press_key("ctrl+shift+r").expect("reconnect");
    app.wait_for("Replacement session")
        .expect("replacement stream");
    assert_eq!(app.screen().enabled("role:button[Save task]"), Ok(true));
    app.press("role:button[Save task]")
        .expect("attempt stale edit");
    app.wait_for(SESSION_CHANGED).expect("session refusal");
    assert_eq!(
        app.screen().input_text("label:Title"),
        Ok(Some("Keep my edit"))
    );
    assert!(read_calls(&mut app)[0].is_empty());
}

#[test]
fn thread_automations_stop_editing_a_task_moved_to_another_thread() {
    assert_thread_task_is_stale(Case::ThreadTaskMoved);
}

#[test]
fn thread_automations_stop_editing_a_task_moved_to_another_project() {
    assert_thread_task_is_stale(Case::ThreadTaskProjectChanged);
}

#[test]
fn thread_automations_stop_editing_a_recreated_task_with_the_same_id() {
    assert_thread_task_is_stale(Case::ThreadTaskRecreated);
}

fn assert_thread_task_is_stale(case: Case) {
    let mut app = thread_panel(case, crate::support::DESKTOP);
    app.press("role:button[Edit Daily summary]")
        .expect("open editor");
    assert_eq!(app.screen().enabled("role:button[Save task]"), Ok(true));
    app.press_key("ctrl+shift+y")
        .expect("move task in the same session");
    app.wait_for("This task is no longer available.")
        .expect("editor reports the task moved");
    assert_eq!(app.screen().enabled("role:button[Save task]"), Ok(false));
    assert!(read_calls(&mut app)[0].is_empty());
}

fn open_thread_delete_confirmation(app: &mut Headless) {
    app.press("role:button[Delete Daily summary]")
        .expect("request deletion");
    app.wait_for("role:button[Confirm]")
        .expect("confirmation open");
}

#[test]
fn thread_automations_refuse_to_delete_a_task_moved_to_another_thread() {
    let mut app = thread_panel(Case::ThreadTaskMoved, crate::support::DESKTOP);
    open_thread_delete_confirmation(&mut app);
    app.press_key("ctrl+shift+y")
        .expect("move task in the same session");
    app.wait_for_gone("role:button[Edit Daily summary]", nsh_testing::WAIT)
        .expect("moved task left the list");
    app.press("role:button[Confirm]")
        .expect("try to confirm deletion");
    app.wait_for(SESSION_CHANGED).expect("refuse moved task");
    assert!(read_calls(&mut app)[3].is_empty());
}

#[test]
fn thread_automations_close_the_delete_confirmation_on_thread_switch() {
    let mut app = thread_panel(Case::ThreadPanel, crate::support::DESKTOP);
    open_thread_delete_confirmation(&mut app);
    switch_to_beta(&mut app);
    app.wait_for_gone("role:button[Confirm]", nsh_testing::WAIT)
        .expect("Alpha confirmation closed");
    assert!(read_calls(&mut app)[3].is_empty());
}

#[test]
fn thread_automations_close_the_delete_confirmation_on_compact_navigation() {
    let mut app = thread_panel(Case::ThreadCompactNavigation, crate::support::PHONE);
    open_thread_delete_confirmation(&mut app);
    app.press_key("ctrl+shift+k")
        .expect("push a route over Alpha");
    app.wait_for("Compact route above Alpha")
        .expect("new route is active");
    app.wait_for_gone("role:button[Confirm]", nsh_testing::WAIT)
        .expect("covered thread's confirmation closed");
    assert!(read_calls(&mut app)[3].is_empty());
    app.press_key("ctrl+shift+b").expect("back to Alpha");
    app.wait_for("Alpha thread").expect("Alpha is active again");
    if !app
        .screen()
        .matches("role:button[Delete Daily summary]")
        .expect("check details")
    {
        app.press("role:button[Toggle thread details panel]")
            .expect("reopen details");
    }
    open_thread_delete_confirmation(&mut app);
}

#[test]
fn thread_automations_lost_replies_report_uncertainty_without_replay() {
    for (case, index) in [
        (Case::ThreadCreateLost, 0),
        (Case::ThreadRunLost, 2),
        (Case::ThreadDeleteLost, 3),
    ] {
        let mut app = thread_panel(case, crate::support::DESKTOP);
        match case {
            Case::ThreadCreateLost => create_thread_task(&mut app),
            Case::ThreadRunLost => app
                .press("role:button[Run Daily summary now]")
                .expect("run task"),
            Case::ThreadDeleteLost => {
                app.press("role:button[Delete Daily summary]")
                    .expect("request deletion");
                app.press("role:button[Confirm]").expect("confirm deletion");
            }
            _ => unreachable!(),
        }
        assert_thread_lost_reply(&mut app, index);
    }
}

fn assert_thread_lost_reply(app: &mut Headless, index: usize) {
    assert_eq!(read_calls(app)[index].len(), 1);
    assert_lost_reply(app);
    assert_eq!(read_calls(app)[index].len(), 1);
}

#[test]
fn thread_automations_a_lost_edit_reply_keeps_the_draft_and_reports_uncertainty() {
    let mut app = thread_panel(Case::ThreadEditLost, crate::support::DESKTOP);
    app.press("role:button[Edit Daily summary]")
        .expect("open editor");
    replace_text(&mut app, "label:Title", "Edited summary");
    app.press("role:button[Save task]").expect("save the edit");
    assert_thread_lost_reply(&mut app, 0);
    assert_eq!(
        app.screen().input_text("label:Title"),
        Ok(Some("Edited summary"))
    );
}

#[test]
fn thread_automations_a_lost_pause_reply_reports_uncertainty() {
    let mut app = thread_panel(Case::ThreadPauseLost, crate::support::DESKTOP);
    app.press("role:switch[Pause Daily summary]")
        .expect("pause");
    assert_thread_lost_reply(&mut app, 1);
}

#[test]
fn thread_automations_a_lost_resume_reply_reports_uncertainty() {
    let mut app = thread_panel(Case::ThreadResumeLost, crate::support::DESKTOP);
    app.press("role:switch[Resume Daily summary]")
        .expect("resume");
    assert_thread_lost_reply(&mut app, 1);
}

#[test]
fn thread_automations_read_scope_keeps_mutations_disabled() {
    let mut app = thread_panel(Case::ThreadReadOnly, crate::support::DESKTOP);
    for label in [
        "New task",
        "Edit Daily summary",
        "Run Daily summary now",
        "Delete Daily summary",
    ] {
        let selector = format!("role:button[{label}]");
        assert_eq!(app.screen().enabled(&selector), Ok(false), "{label}");
        let _ = app.press(&selector);
    }
    let toggle = "role:switch[Pause Daily summary]";
    assert_eq!(app.screen().enabled(toggle), Ok(false));
    let _ = app.press(toggle);
    assert!(!app.screen().shows("Save task"));
    assert!(!app.screen().shows("Confirm"));
    assert!(read_calls(&mut app)[..4].iter().all(Vec::is_empty));
}

#[test]
fn thread_automations_manage_opens_scheduled_tasks_settings() {
    let mut app = thread_panel(Case::ThreadPanel, crate::support::DESKTOP);
    app.press("role:button[Manage scheduled tasks]")
        .expect("open settings");
    app.wait_for("Scheduled tasks").expect("scheduler settings");
    app.wait_for("Project reminder")
        .expect("environment-wide list");
}

#[test]
fn thread_automations_report_a_list_failure() {
    let mut app = start_with(false, false, true, Case::ThreadPanel);
    app.wait_for("Alpha thread").expect("active thread loaded");
    if !app
        .screen()
        .matches("id:thread-automations")
        .expect("check details")
    {
        app.press("role:button[Toggle thread details panel]")
            .expect("open details");
    }
    app.wait_for("Could not load automations")
        .expect("list failure");
    assert!(app.screen().shows("Schedule read failed"));
    assert!(!app.screen().shows("No automations for this thread"));
}
