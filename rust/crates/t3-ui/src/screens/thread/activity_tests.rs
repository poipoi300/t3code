use super::{banner_lane, now};
use crate::{
    runtime::{Rt, host::Choice, tasks::TaskOwner},
    screens::{
        composer::banners::{StackOptions, composer_banner_stack},
        panel::{Action, PanelHost, Surface, SurfaceContent},
    },
    state::nav::{Navigator, Route},
};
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
        environment::{self, FakeEnvironment},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const AT: &str = "2026-11-13T12:00:00.000Z";
const DISPATCH: &str = "orchestration.dispatchCommand";
const FORCE: &str = "orchestration.forceStopThread";
const SWITCH: &str = "vcs.switchRef";
const VCS_STATUS: &str = "subscribeVcsStatus";
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PropEnum)]
enum Scene {
    #[default]
    Stop,
    Force,
    ForceReadOnly,
    Question,
    PanelQuestion,
    PanelForce,
    Approval,
    ParentWaiting,
    GoalFailure,
    GoalUnavailable,
    GoalSelectionChanged,
    Background,
    BackgroundFailure,
    BackgroundChild,
    Branch,
    Extension,
    Copy,
    CopyFailed,
    DismissOffline,
    LocalOverServer,
    StopFailureThenGoal,
    BranchMetadataFailure,
    BranchMetadataReplyLost,
    ProviderDisconnected,
    LocalTransportError,
    UnicodeError,
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    scene: Scene,
}

#[component]
fn ActivityFixture(props: FixtureProps) -> impl IntoElement {
    crate::theme::install(&Default::default());
    let owner = TaskOwner::here();
    let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = FakeEnvironment::new("activity", spawn.clone());
    server.register(FORCE, CallKind::Unary);
    server.register(SWITCH, CallKind::Unary);
    server.register(VCS_STATUS, CallKind::Stream);
    server.edit_config(|config| {
        let mut provider = sample(include_str!(
            "../../../../../fixtures/samples/ServerProvider.jsonl"
        ));
        provider["instanceId"] = json!("codex");
        provider["driver"] = json!("codex");
        provider["enabled"] = json!(true);
        provider["availability"] = Value::Null;
        config["providers"] = json!([provider]);
    });
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("activity".into()),
        thread: ThreadId("parent".into()),
    };
    let mut shell = environment::shell(&[("parent", "Parent"), ("child", "Child thread")]);
    let mut projection = environment::projection("parent", "Parent", json!([]), json!([]));
    let mut run = json!({
        "id":"run","threadId":"parent","ordinal":1,"status":"completed",
        "providerInstanceId":"codex","modelSelection":projection["thread"]["modelSelection"],
        "providerThreadId":null,"userMessageId":"message","rootNodeId":null,"activeAttemptId":null,
        "requestedAt":AT,"startedAt":AT,"completedAt":null,"checkpointId":null,"contextHandoffId":null
    });
    let scene = props.scene;
    let held_metadata_reply = stored(None);
    match scene {
        Scene::Stop | Scene::Force | Scene::ForceReadOnly | Scene::PanelForce => {
            run["status"] = json!("running");
            let mut item = turn_item("run_interrupt_request", "completed");
            item["message"] = json!("Stop requested");
            if scene != Scene::Stop {
                item["unresponsiveAt"] = json!("2026-11-13T12:00:15.000Z");
            }
            projection["turnItems"] = json!([item]);
            server.edit_config(|config| {
                config["environment"]["capabilities"]["threadForceStop"] = json!(true)
            });
            if scene == Scene::ForceReadOnly {
                server.set_permissions(&["orchestration:read"]);
            }
            server.reply(
                FORCE,
                Ok(json!({"outcome":"released","sharedWithThreadIds":[]})),
            );
        }
        Scene::Question | Scene::PanelQuestion | Scene::Approval | Scene::ParentWaiting => {
            let kind = if scene == Scene::Approval {
                "command"
            } else {
                "user_input"
            };
            if scene == Scene::Approval {
                shell["threads"][1]["lineage"] = json!({"rootThreadId":"parent","parentThreadId":"parent","relationshipToParent":"subagent"});
                shell["threads"][1]["activeRunId"] = json!("child-run");
                shell["threads"][1]["status"] = json!("waiting");
            } else {
                shell["threads"][1]["lineage"] = json!({"rootThreadId":"parent","parentThreadId":"parent","relationshipToParent":"fork","sideChat":true});
            }
            shell["threads"][1]["pendingRuntimeRequest"] =
                json!({"id":"child-request","kind":kind,"createdAt":AT});
            if scene == Scene::ParentWaiting {
                shell["threads"][0]["pendingRuntimeRequest"] =
                    json!({"id":"parent-request","kind":"user_input","createdAt":AT});
            }
        }
        Scene::GoalFailure | Scene::GoalUnavailable | Scene::GoalSelectionChanged => {
            shell["threads"][0]["goal"] =
                json!({"objective":"Keep the timeline useful", "status":"paused"});
            if scene == Scene::GoalUnavailable {
                server.edit_config(|config| {
                    config["providers"][0]["availability"] = json!("unavailable");
                });
            } else if scene == Scene::GoalFailure {
                for message in ["Resume refused", "Clear refused"] {
                    server.reply(DISPATCH, Err(json!({"_tag":"EnvironmentAuthorizationError","message":message,"requiredScope":"orchestration:operate"})));
                }
            }
        }
        Scene::Background | Scene::BackgroundFailure | Scene::StopFailureThenGoal => {
            let mut item = turn_item("command_execution", "running");
            item["input"] = json!("cargo check");
            projection["turnItems"] = json!([item]);
            server.edit_config(|config| {
                config["environment"]["capabilities"]["threadStop"] = json!(true)
            });
            if scene != Scene::Background {
                server.reply(DISPATCH, Err(json!({"_tag":"EnvironmentAuthorizationError","message":"Stop refused","requiredScope":"orchestration:operate"})));
            }
            if scene == Scene::StopFailureThenGoal {
                shell["threads"][0]["goal"] =
                    json!({"objective":"Keep the timeline useful", "status":"paused"});
            }
        }
        Scene::BackgroundChild => {
            let mut item = turn_item("subagent", "running");
            for (key, value) in [
                ("subagentId", json!("agent")),
                ("origin", json!("app_owned")),
                ("driver", json!("codex")),
                ("providerInstanceId", json!("codex")),
                ("childThreadId", json!("child")),
                ("prompt", json!("Check workspace")),
                ("progress", json!("Reviewing changes")),
                ("result", Value::Null),
            ] {
                item[key] = value;
            }
            projection["turnItems"] = json!([item]);
        }
        Scene::Branch | Scene::BranchMetadataFailure | Scene::BranchMetadataReplyLost => {
            shell["threads"][0]["branch"] = json!("feature/now");
            projection["thread"]["branch"] = json!("feature/now");
            let mut status = sample(include_str!(
                "../../../../../fixtures/samples/VcsStatusStreamEvent.jsonl"
            ));
            status["local"]["refName"] = json!("main");
            server.stream_snapshot(VCS_STATUS, vec![status]);
            server.set_permissions(&[
                "orchestration:read",
                "orchestration:operate",
                "source-control:write",
            ]);
            if scene == Scene::Branch {
                server.reply(SWITCH, Ok(json!({"refName":"feature/now"})));
            } else {
                server.reply(SWITCH, Ok(json!({"refName":"feature/now-renamed"})));
                if scene == Scene::BranchMetadataReplyLost {
                    held_metadata_reply.replace(Some(server.defer_reply(DISPATCH)));
                } else {
                    server.reply(DISPATCH, Err(json!({"_tag":"EnvironmentAuthorizationError","message":"Metadata refused","requiredScope":"orchestration:operate"})));
                }
            }
        }
        Scene::Extension => {
            let mut session = sample(include_str!(
                "../../../../../fixtures/samples/OrchestrationV2ProviderSession.jsonl"
            ));
            session["providerInstanceId"] = json!("codex");
            session["extensionStatuses"] =
                json!([{"key":"queue","text":"Extension ready"},{"key":"meter","text":"3 tasks"}]);
            projection["providerSessions"] = json!([session]);
        }
        Scene::Copy | Scene::CopyFailed => {
            shell["threads"][0]["lastError"] = json!("Workspace limit");
            shell["threads"][0]["lastErrorCode"] = json!("chatgpt_workspace_usage_limit");
            server.script_clipboard_write(scene == Scene::Copy);
        }
        Scene::DismissOffline | Scene::LocalOverServer => {
            shell["threads"][0]["lastError"] = json!("Provider crashed");
        }
        Scene::ProviderDisconnected => {
            shell["threads"][0]["lastError"] = json!("Codex app server disconnected.");
        }
        Scene::LocalTransportError => {
            shell["threads"][0]["lastError"] = json!("A provider failure");
            client
                .thread_actions()
                .set_local_thread_error(key.clone(), "Codex app server disconnected.".into());
        }
        Scene::UnicodeError => {
            shell["threads"][0]["lastError"] = json!("é".repeat(180));
        }
    }
    let child = ThreadKey {
        thread: ThreadId("child".into()),
        ..key.clone()
    };
    if scene == Scene::PanelForce {
        let mut child_projection =
            environment::projection("child", "Child thread", json!([]), json!([]));
        run["threadId"] = json!("child");
        child_projection["runs"] = json!([run]);
        child_projection["turnItems"] = std::mem::replace(&mut projection["turnItems"], json!([]));
        child_projection["turnItems"][0]["threadId"] = json!("child");
        server.set_thread("child", child_projection);
    } else {
        projection["runs"] = json!([run]);
    }
    server.set_shell(shell);
    server.set_thread("parent", projection);
    let recorded_calls = signal(String::new());
    let nav = Navigator::new(Route::Thread(key.clone()));
    provide_context(nav);
    if scene == Scene::GoalSelectionChanged {
        let platform = server.platform();
        let gate = stored(None);
        let child = child.clone();
        on_key("f7", move |_| {
            gate.replace(Some(platform.fake.defer_transaction()));
        });
        on_key("f8", move |_| {
            nav.open(Route::Thread(child.clone()));
            gate.replace(None)
                .expect("held goal write")
                .send(())
                .expect("goal staging started");
        });
    }
    let panel = matches!(scene, Scene::PanelQuestion | Scene::PanelForce).then(|| {
        let host = PanelHost::new(Default::default(), |_| {});
        provide_context(host);
        host
    });
    let active_panel = panel.map(|host| host.panel(key.clone()));
    provide_context(Rt::new(
        client.store().clone(),
        Rc::new(client.clone()),
        Choice::Demo,
    ));
    let correlated = now::live_binding(client.thread_actions(), key.clone());
    let connected = signal(false);
    let hold_socket = stored(None);
    let follow = {
        let client = client.clone();
        let key = key.clone();
        let server = server.clone();
        let child = child.clone();
        async move {
            client.pair(server.pairing()).await.expect("pair");
            client.open_thread(&key);
            if scene == Scene::PanelForce {
                client.open_thread(&child);
            }
            if scene == Scene::LocalOverServer {
                client
                    .thread_actions()
                    .set_local_thread_error(key.clone(), "Stop refused".into());
            }
            connected.set(true);
        }
        .boxed_local()
    };
    owner.spawn(follow);
    let extension = banner_lane::extension_status(key.clone());
    let content = signal(true);
    let (branch, branch_popup) = if matches!(
        scene,
        Scene::Branch | Scene::BranchMetadataFailure | Scene::BranchMetadataReplyLost
    ) {
        let (branch, popup) =
            banner_lane::branch_mismatch(&client, key.clone(), computed(move || content.get()));
        (Some(branch), Some(popup))
    } else {
        (None, None)
    };
    let banners = composer_banner_stack(
        move || {
            extension
                .get()
                .into_iter()
                .chain(branch.and_then(|branch| branch.get()))
                .collect()
        },
        StackOptions::default(),
    );
    crate::ui::toast::toast_provider(
        view().w_full().h_full()
            .child(text(move || nav.top().thread().map(|key| key.thread.0.clone()).unwrap_or_default()))
            .child(text(move || if connected.get() { "Ready".to_owned() } else { String::new() }))
            .child(text(move || {
                if connected.get() && correlated.get().is_none() { "Offline" } else { "" }
            }))
            .child(now::thread_now_with_client(client.clone(), key.clone()))
            .child((scene == Scene::PanelForce).then(|| now::thread_now_with_client(client.clone(), child.clone())))
            .child(active_panel.map(|panel| text(move || {
                panel.with(|panel| panel.active().map(|surface| surface.id.clone()).unwrap_or_default())
            })))
            .child(panel.filter(|_| scene == Scene::PanelForce).map(|host| {
                let key = key.clone();
                nsh_base::button().test_id("select-side-chat").on_press(move || {
                    host.apply(&key, Action::OpenSurface(Surface {
                        id: "side-chat:child".into(),
                        content: SurfaceContent::SideChat { thread_id: child.thread.clone() },
                    }));
                }).child(text(crate::i18n::t("Select side chat")))
            }))
            .child((scene == Scene::StopFailureThenGoal).then(|| {
                let client = client.clone();
                let key = key.clone();
                nsh_base::button().test_id("send-message").on_press(move || {
                    let send = crate::screens::composer::send::send_message(
                        &client, &key, "Continue work".into(),
                        t3_client::operations::ComposerDispatchMode::Auto, Default::default(),
                    );
                    owner.spawn(async move { send.await.expect("send canned message") });
                }).child(text(crate::i18n::t("Send message")))
            }))
            .child(banner_lane::chat_banner_lane(client, key))
            .child(banners)
            .child(branch_popup)
            .child(nsh_base::button().test_id("snapshot-calls").on_press({ let server = server.clone(); move || {
                recorded_calls.set(json!({
                    "force": server.calls(FORCE), "dispatch": server.calls(DISPATCH), "switch": server.calls(SWITCH),
                }).to_string());
            }}).child(text(crate::i18n::t("Show calls"))))
            .child(text(move || recorded_calls.get()))
            .child({
                let server = server.clone();
                nsh_base::button().test_id("drop-connection").on_press(move || {
                    hold_socket.replace(Some(server.defer_socket()));
                    server.disconnect_sockets();
                }).child(text(crate::i18n::t("Drop")))
            }),
        crate::ui::toast::Position::BottomRight,
    )
}

fn sample(sample: &str) -> Value {
    serde_json::from_str(sample.lines().next().expect("sample")).expect("JSON")
}

fn turn_item(kind: &str, status: &str) -> Value {
    json!({
        "id":"item","type":kind,"threadId":"parent","runId":"run","nodeId":null,
        "providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":1,"status":status,"title":null,"startedAt":AT,"completedAt":null,"updatedAt":AT,
    })
}

fn start(scene: Scene, width: f32) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(width), px(720.)),
        ..EngineConfig::new(Root::new::<ActivityFixture>(move || FixtureProps { scene }))
    })
    .expect("mount activity");
    app.wait_for("Ready").expect("live session");
    app
}

fn calls(app: &mut Headless, method: &str) -> Value {
    app.press("id:snapshot-calls")
        .expect("snapshot fixture requests");
    app.screen()
        .texts()
        .iter()
        .find_map(|text| serde_json::from_str::<Value>(text).ok())
        .expect("recorded calls")[method]
        .clone()
}

#[test]
fn thread_now_changes_stopping_to_force_stop_only_with_permission() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    {
        let mut app = start(Scene::Stop, 800.);
        app.wait_for("Stopping").expect("stop requested");
        assert_eq!(app.screen().count("role:button[Force stop]"), Ok(0));
    }
    {
        let mut app = start(Scene::ForceReadOnly, 800.);
        app.wait_for("Agent not responding to Stop It may be short on memory. Force stop kills its processes.")
            .expect("server marked unresponsive");
        assert_eq!(app.screen().count("role:button[Force stop]"), Ok(0));
    }
    let mut app = start(Scene::Force, 800.);
    app.wait_for(
        "Agent not responding to Stop It may be short on memory. Force stop kills its processes.",
    )
    .expect("server marked unresponsive");
    app.press("role:button[Force stop]").expect("force stop");
    assert_eq!(
        calls(&mut app, "force"),
        json!([{"threadId":"parent","runId":"run"}])
    );
}

#[test]
fn thread_now_opens_waiting_questions_and_approvals_and_defers_to_the_parent() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for (scene, title, label) in [
        (Scene::Question, "Side chat needs input", "Open question"),
        (Scene::Approval, "Subagent needs approval", "Open approval"),
    ] {
        let mut app = start(scene, 800.);
        app.wait_for(title).expect("waiting child");
        app.press(&format!("role:button[{label}]"))
            .expect("open child");
        app.wait_for("child").expect("child route");
    }
    let app = start(Scene::ParentWaiting, 800.);
    assert_eq!(app.screen().count("role:button[Open question]"), Ok(0));
}

#[test]
fn thread_now_goal_failures_use_the_thread_banner() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::GoalFailure, 800.);
    app.wait_for("Goal paused Keep the timeline useful")
        .expect("paused goal");
    for (label, reason) in [("Resume", "Resume refused"), ("Clear", "Clear refused")] {
        app.press(&format!("role:button[{label}]"))
            .expect("goal action");
        app.wait_for(reason).expect("command failure");
        assert_eq!(app.screen().count("role:button[Dismiss error]"), Ok(1));
    }
    let calls = calls(&mut app, "dispatch");
    assert_eq!(calls[0]["text"], "/goal resume");
    assert_eq!(calls[1]["text"], "/goal clear");
}

#[test]
fn thread_now_background_work_discloses_the_command_and_can_stop() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::Background, 800.);
    app.wait_for("Running · cargo check")
        .expect("background command");
    app.press("role:button[Details]")
        .expect("show background details");
    app.wait_for("Background work").expect("background dialog");
    assert!(app.screen().shows("cargo check"));
    app.press_key("escape").expect("close background details");
    app.press("role:button[Stop]")
        .expect("stop background command");
    assert_eq!(calls(&mut app, "dispatch")[0]["type"], "thread.stop");
}

#[test]
fn background_work_opens_its_child_from_the_line_and_from_details() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for details in [false, true] {
        let mut app = start(Scene::BackgroundChild, 800.);
        app.wait_for("Waiting · Check workspace Reviewing changes")
            .expect("background subagent");
        if details {
            app.press("role:button[Details]")
                .expect("show background details");
            app.wait_for("Background work").expect("background dialog");
            app.press("role:button[Open thread]")
                .expect("open background child");
        } else {
            app.press("role:button[Open]")
                .expect("open background child");
        }
        app.wait_for("child").expect("child route");
    }
}

#[test]
fn background_stop_rejection_uses_the_thread_banner() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::BackgroundFailure, 800.);
    app.wait_for("Running · cargo check")
        .expect("background command");
    app.press("role:button[Stop]")
        .expect("stop background command");
    app.wait_for("Stop refused").expect("thread banner");
    app.press("role:button[Dismiss error]")
        .expect("dismiss rejection");
    assert!(!app.screen().shows("Stop refused"));
}

#[test]
fn branch_banner_can_restore_the_thread_branch_or_dismiss_the_notice() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::Branch, 800.);
    app.wait_for("Branch changed from").expect("branch notice");
    app.press("role:button[Restore branch]")
        .expect("review branch restore");
    app.wait_for("Switch to feature/now?")
        .expect("dirty checkout confirmation");
    app.press("role:button[Switch branch]")
        .expect("confirm restore");
    app.wait_for_gone(
        "role:button[Switch branch]",
        std::time::Duration::from_secs(5),
    )
    .expect("confirmation closes");
    assert_eq!(
        calls(&mut app, "switch"),
        json!([{"cwd":"/workspace/project","refName":"feature/now"}])
    );
    app.press("role:button[Dismiss branch change notice]")
        .expect("dismiss notice");
    assert!(!app.screen().shows("Branch changed from"));
}

#[test]
fn extension_banner_preserves_status_order() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::Extension, 800.);
    app.wait_for("Pi · Extension ready · 3 tasks")
        .expect("Pi statuses");
}

#[test]
fn chat_banner_reports_copy_success_and_failure() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for (scene, toast) in [
        (Scene::Copy, "Request copied"),
        (Scene::CopyFailed, "Could not copy the request"),
    ] {
        let mut app = start(scene, 1000.);
        app.wait_for("ChatGPT usage limit reached")
            .expect("usage banner");
        app.press("role:button[Copy request for admin]")
            .expect("copy request");
        app.wait_for(toast).expect("clipboard feedback");
    }
}

#[test]
fn thread_now_reveals_an_overflowed_objective() {
    let _lock = LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = start(Scene::GoalFailure, 245.);
    app.wait_for("Goal paused Keep the timeline useful")
        .expect("paused goal");
    app.press("role:button[Show details: Goal paused]")
        .expect("open full goal details");
    assert_eq!(app.screen().count("id:notice-details-content"), Ok(1));
}

#[path = "activity_regressions.rs"]
mod activity_regressions;

#[cfg(target_os = "linux")]
#[component]
fn SidebarDropBannerFixture() -> impl IntoElement {
    use crate::runtime::Shared;
    use crate::screens::sidebar::{
        RowVariant, SidebarItem,
        row::{RowExtras, RowThreadActionsRuntime, sidebar_thread_row},
    };

    crate::theme::install(&Default::default());
    let tasks = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = FakeEnvironment::at_origin("drop", "http://localhost:5184", spawner.clone());
    server.set_shell(environment::shell(&[("thread", "Drop target")]));
    server.edit_config(|config| {
        config["environment"]["capabilities"]["fileAttachments"] = json!({"maxUploadBytes": 1024});
    });
    let store = ClientStore::default();
    let runtime = Rt::new(
        store.clone(),
        Rc::new(crate::runtime::backend::Unavailable(
            "sidebar drop fixture".into(),
        )),
        Choice::Demo,
    );
    provide_context(runtime);
    let client = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    provide_context(RowThreadActionsRuntime(Rc::new(client.clone())));
    let nav = Navigator::new(Route::Home);
    let key = ThreadKey {
        environment: EnvironmentId("drop".into()),
        thread: ThreadId("thread".into()),
    };
    let pair = client.pair(server.pairing());
    tasks.spawn(async move {
        pair.await.expect("connect fake");
    });
    let shell = runtime.store.shell(key.environment.clone());
    let thread = computed(move || {
        shell.with(|shell| {
            shell
                .as_ref()
                .and_then(|shell| shell.threads.first().cloned().map(Shared))
        })
    });
    let item_key = key.clone();
    let row = computed(move || {
        thread.with(|thread| {
            thread.as_ref().map(|thread| SidebarItem {
                key: item_key.clone(),
                title: thread.title.clone(),
                project: "Drop project".into(),
                activity_at: None,
                active: nav.top().thread() == Some(&item_key),
                variant: RowVariant::Card,
            })
        })
    });
    crate::ui::toast::toast_provider(
        view()
            .w_full()
            .h_full()
            .child(when(
                move || thread.get().is_some(),
                move || {
                    sidebar_thread_row(
                        row,
                        thread,
                        computed(|| None),
                        computed(RowExtras::default),
                        nav,
                    )
                },
            ))
            .child(when(
                move || nav.top().thread().is_some(),
                move || banner_lane::chat_banner_lane(client.clone(), key.clone()),
            )),
        crate::ui::toast::Position::BottomRight,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn lane_33_row_drop_renders_exact_copy_in_the_thread_error_banner() {
    let _lock = LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let root = std::env::temp_dir().join(format!("t3-drop-banner-{}", std::process::id()));
    std::fs::create_dir(&root).expect("temporary files");
    struct RemoveTemp(std::path::PathBuf);
    impl Drop for RemoveTemp {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).expect("remove files");
        }
    }
    let _cleanup = RemoveTemp(root.clone());
    let oversized = root.join("huge.log");
    let empty = root.join("empty.txt");
    let vanished = root.join("vanished.txt");
    let good = root.join("good.txt");
    std::fs::write(&oversized, [b'x'; 1025]).expect("oversized fixture");
    std::fs::write(&empty, b"").expect("empty fixture");
    std::fs::write(&vanished, b"exists before drop").expect("vanishing fixture");
    std::fs::remove_file(&vanished).expect("vanish before read");
    std::fs::write(&good, b"valid").expect("valid fixture");

    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1280.0), px(800.0)),
        ..EngineConfig::new(Root::of::<SidebarDropBannerFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("mount row and banner");
    app.wait_for("id:sidebar-row-card").expect("thread row");
    for (paths, message) in [
        (
            vec![&oversized],
            "'huge.log' exceeds the 1 KB attachment limit.",
        ),
        (vec![&empty], "'empty.txt' is empty or could not be read."),
        (
            vec![&vanished],
            "'vanished.txt' is empty or could not be read.",
        ),
        (
            vec![&good, &oversized],
            "'huge.log' exceeds the 1 KB attachment limit.",
        ),
    ] {
        app.drop_files(
            "id:sidebar-row-card",
            paths
                .iter()
                .map(|path| format!("file://{}", path.display()))
                .collect(),
        )
        .expect("drop on row");
        app.wait_for(message).expect("TS attachment error copy");
        app.press("role:button[Dismiss error]")
            .expect("dismiss real thread banner");
        app.wait_for_gone(&format!("text:{message}"), nsh_testing::WAIT)
            .expect("banner dismissal");
        assert!(!app.screen().shows("Failed to attach files"));
    }
}
