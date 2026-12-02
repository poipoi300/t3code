use super::*;
use crate::runtime::{Rt, host::Choice, services::thread_ops};
use crate::state::nav::{Navigator, Route};
use futures::FutureExt;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value as Json, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::environment,
    types::{SyncStatus, ThreadId},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const AT: &str = "2026-11-13T12:00:00.000Z";

fn sample(input: &str) -> Json {
    serde_json::from_str(input.lines().next().expect("sample")).expect("valid JSON")
}

fn projection() -> Json {
    let mut p = environment::projection("thread", "Two turns", json!([]), json!([]));
    let items: Vec<_> = ["first", "second"]
        .into_iter()
        .enumerate()
        .map(|(i, id)| {
            json!({"id":id,"type":"user_message","threadId":"thread","runId":id,"nodeId":null,
            "providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
            "ordinal":i+1,"status":"completed","title":null,"startedAt":AT,"completedAt":AT,
            "updatedAt":AT,"messageId":id,"text":format!("{id} prompt"),"inputIntent":"turn_start",
            "attachments":[],"createdBy":"user","creationSource":"web"})
        })
        .collect();
    p["turnItems"] = json!(items);
    p["visibleTurnItems"] = json!(items.iter().enumerate().map(|(position,item)| json!({
        "position":position,"visibility":"local","sourceThreadId":"thread","sourceItemId":item["id"],"item":item
    })).collect::<Vec<_>>());
    p["thread"]["activeProviderThreadId"] = json!("pt");
    p["providerThreads"] = json!([{"id":"pt","driver":"codex","providerInstanceId":"codex",
        "providerSessionId":"s","appThreadId":"thread","ownerNodeId":null,"nativeThreadRef":null,
        "nativeConversationHeadRef":null,"status":"idle","firstRunOrdinal":1,"lastRunOrdinal":1,
        "handoffIds":[],"forkedFrom":null,"createdAt":AT,"updatedAt":AT}]);
    p["runs"] = json!([{"id":"first","threadId":"thread","ordinal":1,"providerInstanceId":"codex",
        "modelSelection":p["thread"]["modelSelection"],"providerThreadId":"pt","userMessageId":"first",
        "rootNodeId":null,"activeAttemptId":"attempt","status":"completed","requestedAt":AT,
        "startedAt":AT,"completedAt":AT,"checkpointId":"checkpoint","contextHandoffId":null}]);
    p["providerTurns"] = json!([{"id":"turn","providerThreadId":"pt","nodeId":"node",
        "runAttemptId":"attempt","nativeTurnRef":null,"ordinal":1,"status":"completed","startedAt":AT,"completedAt":AT}]);
    p["checkpoints"] = json!([{"id":"checkpoint","scopeId":"scope","threadId":"thread","nodeId":"node",
        "runId":"first","parentCheckpointId":null,"ordinalWithinScope":1,"appRunOrdinal":1,"ref":"ref",
        "status":"ready","capturedAt":AT,"files":[{"path":"a.rs","kind":"modified","additions":2,"deletions":1}],
        "filesTotal":{"count":2,"additions":5,"deletions":1}}]);
    p["messages"] = json!([{"id":"reply","threadId":"thread","runId":"first","nodeId":null,
        "role":"assistant","text":"reply","attachments":[],"streaming":false,"createdBy":"agent",
        "creationSource":"web","createdAt":AT,"updatedAt":AT}]);
    p
}

#[component]
fn TwoTurns() -> impl IntoElement {
    fixture(false)
}
#[component]
fn ReadOnly() -> impl IntoElement {
    fixture(true)
}

fn fixture(read_only: bool) -> impl IntoElement {
    crate::theme::install(&Default::default());
    let owner = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    if read_only {
        server.set_permissions(&["orchestration:read"]);
    }
    server.set_shell(environment::shell(&[("thread", "Two turns")]));
    server.set_thread("thread", projection());
    server.edit_config(|config| {
        let mut provider = sample(include_str!(
            "../../../../../fixtures/samples/ServerProvider.jsonl"
        ));
        provider["instanceId"] = json!("codex");
        provider["supportsConversationRollback"] = json!(true);
        config["providers"] = json!([provider]);
    });
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    provide_context(Rt::new(
        store.clone(),
        Rc::new(client.clone()),
        Choice::Demo,
    ));
    provide_context(Navigator::new(Route::Thread(key.clone())));
    provide_context(thread_ops::timeline_rewind(&client));
    provide_context(thread_ops::approval_services(&client));
    let pair = client.pair(server.pairing());
    let open = key.clone();
    spawner(
        async move {
            pair.await.expect("paired");
            client.open_thread(&open);
        }
        .boxed_local(),
    );
    let services = TimelineServices::new(key.clone());
    let input = rewind_inputs(key.clone(), &services);
    let scope = key.clone();
    view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .test_id("cache")
                .on_press(move || {
                    let generation = store.snapshot().environments[&scope.environment].session;
                    store.update_thread(&scope, generation, |thread| {
                        thread.status = SyncStatus::Cached;
                        true
                    });
                })
                .child(text(t("Use cached thread"))),
        )
        .child(text(move || {
            serde_json::to_string(&input.get().turn_diff_summaries).expect("summaries")
        }))
        .child(timeline(key))
}

fn start(root: Root) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1280.), px(850.)),
        ..EngineConfig::new(root)
    })
    .expect("timeline");
    app.wait_for("second prompt").expect("second turn");
    app
}

#[test]
fn read_only_timeline_retains_the_complete_checkpoint_summary() {
    let app = start(Root::of::<ReadOnly>());
    assert_eq!(app.screen().count("role:button[Edit from here]"), Ok(0));
    let summaries = app
        .screen()
        .texts()
        .into_iter()
        .find_map(|s| serde_json::from_str::<Vec<Json>>(s).ok())
        .expect("summary");
    assert_eq!(
        summaries,
        vec![
            json!({"checkpointId":"checkpoint","scopeId":"scope","runId":"first",
        "checkpointTurnCount":1,"checkpointRef":"ref","status":"ready","completedAt":AT,
        "assistantMessageId":"reply","files":[{"path":"a.rs","kind":"modified","additions":2,"deletions":1}],
        "filesTotal":{"count":2,"additions":5,"deletions":1}})
        ]
    );
}

#[test]
fn second_turn_edit_uses_the_previous_checkpoint_even_with_cached_history() {
    let mut app = start(Root::of::<TwoTurns>());
    let edit = "role:button[Edit from here]";
    app.wait_for(edit).expect("previous turn checkpoint");
    assert_eq!(
        app.screen().count(edit),
        Ok(1),
        "no root checkpoint for the first prompt"
    );
    app.press("id:cache")
        .expect("cached history with the same operate grant");
    assert_eq!(app.screen().count(edit), Ok(1));
    app.press(edit).expect("edit cached history");
    app.wait_for("text:/Reconnect .* before reverting checkpoints/")
        .expect("reconnect instruction");
}

const SETUP_STREAM: &str = "subscribeWorktreeSetup";
const SETUP_CANCEL: &str = "worktreeSetup.cancel";

fn worktree_snapshot(phase: &str, sequence: u64) -> Json {
    let running = phase == "running";
    json!({
        "threadId":"thread","phase":phase,"sequence":sequence,
        "startedAt":AT,"endedAt":if running { None } else { Some(AT) },
        "branch":"t3/feature","baseRef":"main","worktreePath":"/repo/feature",
        "setupScript":null,"error":if phase == "failed" { Some("Checkout failed") } else { None },
        "stages":[{"id":"checkout","status":match phase {
                "running" => "running",
                "failed" => "failed",
                _ => "skipped",
            },
            "startedAt":AT,"endedAt":null,"percent":42,"detail":null,"tail":[]}]
    })
}

#[component]
fn SetupAndCompaction() -> impl IntoElement {
    use crate::runtime::tasks::TaskOwner;
    use t3_client::testing::CallKind;

    crate::theme::install(&Default::default());
    let owner = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner);
    // Cancel is server-authorized. The client does not require an operate grant to offer it.
    server.set_permissions(&["orchestration:read"]);
    let mut shell = environment::shell(&[("thread", "Setup")]);
    shell["threads"][0]["worktreePath"] = json!("/repo/feature");
    server.set_shell(shell);
    let mut projection = environment::projection("thread", "Setup", json!([]), json!([]));
    let item = json!({"id":"compact","type":"compaction","threadId":"thread","runId":null,
        "nodeId":null,"providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,
        "parentItemId":null,"ordinal":1,"status":"completed","title":null,"startedAt":AT,
        "completedAt":AT,"updatedAt":AT,"driver":null,"beforeTokenCount":899_000,"afterTokenCount":19_000});
    let run = json!({
        "id":"run","threadId":"thread","ordinal":1,"providerInstanceId":"codex",
        "modelSelection": projection["thread"]["modelSelection"],"providerThreadId":null,
        "userMessageId":"first","rootNodeId":null,"activeAttemptId":null,"status":"running",
        "requestedAt":AT,"startedAt":null,"completedAt":null,"checkpointId":null,"contextHandoffId":null
    });
    let mut queued = run.clone();
    queued["id"] = json!("queued");
    queued["ordinal"] = json!(2);
    queued["userMessageId"] = json!("followup");
    queued["status"] = json!("queued");
    queued["startedAt"] = Json::Null;
    projection["runs"] = json!([run, queued]);
    projection["turnItems"] = json!([&item]);
    projection["visibleTurnItems"] = json!([{
        "position":0,"visibility":"local","sourceThreadId":"thread","sourceItemId":"compact","item":item
    }]);
    server.set_thread("thread", projection);
    server.register(SETUP_STREAM, CallKind::Stream);
    server.register(SETUP_CANCEL, CallKind::Unary);
    let progress = server.stream_updates(SETUP_STREAM);
    server.stream_snapshot(SETUP_STREAM, vec![Json::Null]);
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        Rc::new(move |future| owner.spawn(future)),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    provide_context(thread_ops::worktree_setup(&client));
    provide_context(Rt::new(
        store.clone(),
        Rc::new(client.clone()),
        Choice::Demo,
    ));
    provide_context(Navigator::new(Route::Thread(key.clone())));
    let pairing = client.pair(server.pairing());
    let open = key.clone();
    let initial = progress.clone();
    let follow_client = client.clone();
    owner.spawn(async move {
        pairing.await.expect("paired");
        follow_client.open_thread(&open);
        initial
            .unbounded_send(worktree_snapshot("running", 1))
            .expect("setup stream");
    });
    server.reply(SETUP_CANCEL, Ok(json!({"cancelled":true})));
    let reconnect_server = server.clone();
    let reconnect_environment = key.environment.clone();
    let failure = progress.clone();
    let handed_off = progress.clone();
    let scope = key.clone();
    view().w_full().h_full()
        .child(nsh_base::button().test_id("settle-setup").on_press(move || {
            assert_eq!(server.calls(SETUP_CANCEL), vec![json!({"threadId":"thread"})]);
            progress.unbounded_send(worktree_snapshot("cancelled", 2)).expect("setup stream");
        }).child(text(t("Settle cancel"))))
        .child(nsh_base::button().test_id("fail-setup").on_press(move || {
            failure.unbounded_send(worktree_snapshot("failed", 2)).expect("setup stream");
        }).child(text(t("Fail setup"))))
        .child(nsh_base::button().test_id("handoff-setup").on_press(move || {
            let generation = store.snapshot().environments[&scope.environment].session;
            store.update_shell(&scope.environment, generation, |shell| {
                let thread = &mut Rc::make_mut(shell.snapshot.as_mut().expect("live shell")).threads[0];
                thread.status = t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Queued;
                thread.latest_run_id = Some(RunId("queued".into()));
                thread.active_run_id = Some(RunId("run".into()));
                thread.activity_run_status = Some(Some(
                    t3_contracts::orchestration_v2::ThreadShellActivityRunStatus::Running,
                ));
                thread.activity_run_started_at = Some(Some(t3_contracts::WireDateTime(AT.into())));
                thread.latest_run_started_at = Some(None);
                true
            });
            let mut setup = worktree_snapshot("running", 2);
            setup["stages"].as_array_mut().expect("stages").push(json!({
                "id":"agent","status":"done","startedAt":AT,"endedAt":AT,"percent":null,"detail":null,"tail":[]
            }));
            handed_off.unbounded_send(setup).expect("setup stream");
        }).child(text(t("Hand off setup"))))
        .child(nsh_base::button().test_id("reconnect-setup").on_press(move || {
            let mut shell = environment::shell(&[("thread", "Setup")]);
            let thread = &mut shell["threads"][0];
            thread["worktreePath"] = json!("/repo/feature");
            thread["status"] = json!("completed");
            thread["latestRunId"] = json!("run");
            thread["latestRunStartedAt"] = json!(AT);
            reconnect_server.set_shell(shell);
            let reconnect = client.reconnect(&reconnect_environment);
            owner.spawn(async move { reconnect.await.expect("reconnected"); });
        }).child(text(t("Reconnect setup"))))
        .child(timeline(key))
}

fn start_setup_and_compaction() -> Headless {
    Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1280.), px(850.)),
        ..EngineConfig::new(Root::of::<SetupAndCompaction>())
    })
    .expect("timeline")
}

#[test]
fn production_timeline_shows_setup_progress_and_cancels_without_confirmation() {
    let mut app = start_setup_and_compaction();
    app.wait_for("role:region[Worktree setup]")
        .expect("named setup card");
    app.wait_for("Setting up worktree…")
        .expect("preparing status");
    app.wait_for("42%").expect("checkout progress");
    let details = "role:button[Details]";
    assert_eq!(
        app.screen()
            .accessibility_state(details)
            .expect("Details toggle")
            .expanded,
        Some(false)
    );
    app.press(details).expect("expand details");
    app.wait_for("label:t3/feature").expect("branch details");
    assert_eq!(
        app.screen()
            .accessibility_state(details)
            .expect("Details toggle")
            .expanded,
        Some(true)
    );
    app.press("role:button[Cancel]").expect("direct cancel");
    app.press("id:settle-setup")
        .expect("send the next setup snapshot");
    app.wait_for("Worktree setup cancelled")
        .expect("settled setup header");
    assert_eq!(app.screen().count("role:button[Cancel]"), Ok(0));
}

#[test]
fn production_timeline_retires_running_setup_after_reconnect_to_an_empty_tracker() {
    let mut app = start_setup_and_compaction();
    app.wait_for("42%").expect("setup is running");
    app.wait_for("role:button[Cancel]")
        .expect("running setup can be cancelled");
    app.press("id:reconnect-setup").expect("reconnect");
    app.wait_for_gone(
        "role:region[Worktree setup]",
        std::time::Duration::from_secs(5),
    )
    .expect("stale setup is gone after reconnect");
    assert_eq!(app.screen().count("role:button[Cancel]"), Ok(0));
    assert!(!app.screen().shows("Setting up worktree…"));
}

#[test]
fn production_timeline_shows_setup_failure_and_removes_cancel() {
    let mut app = start_setup_and_compaction();
    app.wait_for("42%").expect("setup is running");
    app.press("id:fail-setup").expect("deliver setup failure");
    app.wait_for("Worktree setup failed")
        .expect("settled setup header");
    app.wait_for("Checkout failed").expect("setup error");
    assert_eq!(app.screen().count("role:button[Cancel]"), Ok(0));
}

#[test]
fn production_timeline_mounts_compaction_from_the_thread_projection() {
    let mut app = start_setup_and_compaction();
    app.wait_for("label:Context compacted 899K → 19K tokens")
        .expect("named compaction row");
    app.wait_for("19K tokens").expect("token count");
    assert_eq!(app.screen().count("id:context-compaction"), Ok(1));
}

#[test]
fn production_timeline_keeps_setup_in_the_background_with_a_queued_followup() {
    let mut app = start_setup_and_compaction();
    app.wait_for("42%").expect("setup is running");
    app.press("id:handoff-setup")
        .expect("hand off to the agent");
    let chip = "role:button[Background setup is still running: Setup script. Show setup progress.]";
    app.wait_for(chip).expect("background setup button");
    assert_eq!(app.screen().count("role:region[Worktree setup]"), Ok(0));
    app.press(chip).expect("show setup progress");
    app.wait_for("role:region[Worktree setup]")
        .expect("setup popover");
    app.wait_for("42%").expect("progress continues");
    assert_eq!(app.screen().count("role:button[Cancel]"), Ok(0));
}

const DISPATCH: &str = "orchestration.dispatchCommand";

#[component]
fn PreparationRetry() -> impl IntoElement {
    preparation_retry_fixture(false)
}

#[component]
fn ReadOnlyPreparationRetry() -> impl IntoElement {
    preparation_retry_fixture(true)
}

fn preparation_retry_fixture(read_only: bool) -> impl IntoElement {
    use crate::ui::toast::{Position, toast_manager, toasts};

    crate::theme::install(&Default::default());
    let owner = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    if read_only {
        server.set_permissions(&["orchestration:read"]);
    }
    server.set_shell(environment::shell(&[("thread", "Setup")]));
    let mut projection = projection();
    projection["runs"][0]["status"] = json!("failed");
    projection["runs"][0]["workspacePreparation"] = json!({"type":"worktree","baseRef":"main"});
    let failure = json!({
        "id":"setup-error","type":"error","threadId":"thread","runId":"first","nodeId":null,
        "providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":3,"status":"failed","title":null,"startedAt":AT,"completedAt":AT,"updatedAt":AT,
        "failure":{"class":"validation_error","message":"Checkout failed",
            "code":"workspace_preparation_failed","retryable":false}
    });
    projection["turnItems"]
        .as_array_mut()
        .expect("items")
        .push(failure.clone());
    projection["visibleTurnItems"].as_array_mut().expect("visible items").push(json!({
        "position":2,"visibility":"local","sourceThreadId":"thread","sourceItemId":"setup-error",
        "item":failure
    }));
    server.set_thread("thread", projection);
    server.reply(DISPATCH, Ok(json!({"sequence":2})));
    server.reply(DISPATCH, Err(json!({
        "_tag":"OrchestrationV2DispatchCommandError","commandId":"c",
        "commandType":"prepared-run.retry","message":"Retry refused","detail":"Worktree is locked"
    })));
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Demo));
    provide_context(Navigator::new(Route::Thread(ThreadKey {
        environment: key.environment.clone(),
        thread: ThreadId("different-thread".into()),
    })));
    let pairing = client.pair(server.pairing());
    let open = key.clone();
    spawner(
        async move {
            pairing.await.expect("paired");
            client.open_thread(&open);
        }
        .boxed_local(),
    );

    view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .test_id("check-retry")
                .on_press(move || {
                    let calls = server.calls(DISPATCH);
                    if read_only {
                        assert!(calls.is_empty(), "read-only sessions must not send Retry");
                    } else {
                        assert_eq!(calls.len(), 1, "the first click sent Retry");
                        assert_eq!(calls[0]["type"], "prepared-run.retry");
                        assert_eq!(calls[0]["threadId"], "thread");
                        assert_eq!(calls[0]["runId"], "first");
                    }
                })
                .child(text(t("Check retry calls"))),
        )
        .child(timeline(key))
        .child(toasts(toast_manager(), Position::TopRight, || None))
}

#[test]
fn production_timeline_retry_uses_its_thread_and_reports_server_failure() {
    let mut app = start(Root::of::<PreparationRetry>());
    let retry = "role:button[Retry]";
    app.wait_for(retry).expect("failed preparation has Retry");
    app.press(retry).expect("retry the displayed thread");
    app.press("id:check-retry")
        .expect("verify dispatched retry");
    app.press(retry).expect("retry again after completion");
    app.wait_for("text:/Worktree is locked/")
        .expect("retry refusal is visible in a toast");
}

#[test]
fn production_timeline_retry_reports_read_only_permission() {
    let mut app = start(Root::of::<ReadOnlyPreparationRetry>());
    let retry = "role:button[Retry]";
    app.wait_for(retry).expect("failed preparation has Retry");
    app.press(retry).expect("attempt retry");
    app.wait_for("text:/authorization denied/")
        .expect("permission failure is visible in a toast");
    app.press("id:check-retry")
        .expect("verify no retry was sent");
}

#[component]
fn CheckpointNavigation() -> impl IntoElement {
    checkpoint_navigation_fixture(CheckpointDiffs::FailSecond)
}

#[component]
fn TruncatedCheckpointNavigation() -> impl IntoElement {
    checkpoint_navigation_fixture(CheckpointDiffs::Truncated)
}

#[derive(Clone, Copy)]
enum CheckpointDiffs {
    FailSecond,
    Truncated,
}

fn checkpoint_navigation_fixture(diffs: CheckpointDiffs) -> impl IntoElement {
    use crate::runtime::services::diff::diff_panel_runtime;
    use crate::screens::palette::{command_palette, palette_controller};
    use crate::screens::panel::{
        PanelHost, PanelRegistry, diff::diff_panel_registration, right_panel_tabs,
    };
    use t3_client::testing::CallKind;

    crate::theme::install(&Default::default());
    let owner = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    server.set_permissions(&["orchestration:read"]);
    server.set_shell(environment::shell(&[("thread", "Two turns")]));
    let mut p = projection();
    let assistant = json!({
        "id":"answer","type":"assistant_message","threadId":"thread","runId":"first","nodeId":null,
        "providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":2,"status":"completed","title":null,"startedAt":AT,"completedAt":AT,
        "updatedAt":AT,"messageId":"reply","text":"First reply","streaming":false
    });
    p["turnItems"][1]["ordinal"] = json!(3);
    p["visibleTurnItems"][1]["item"]["ordinal"] = json!(3);
    p["visibleTurnItems"][1]["position"] = json!(2);
    p["turnItems"]
        .as_array_mut()
        .expect("items")
        .insert(1, assistant.clone());
    p["visibleTurnItems"].as_array_mut().expect("visible items").insert(1, json!({
        "position":1,"visibility":"local","sourceThreadId":"thread","sourceItemId":"answer","item":assistant
    }));
    p["checkpoints"][0]["files"][0]["path"] = json!("src/a.rs");
    p["checkpoints"][0]["files"]
        .as_array_mut()
        .expect("checkpoint files")
        .push(json!({"path":"0.rs","kind":"modified","additions":1,"deletions":1}));
    p["checkpoints"][0]["filesTotal"]["count"] = json!(122);
    let mut second = p["checkpoints"][0].clone();
    second["id"] = json!("checkpoint-2");
    second["runId"] = json!("second");
    second["appRunOrdinal"] = json!(2);
    second["ordinalWithinScope"] = json!(2);
    p["checkpoints"]
        .as_array_mut()
        .expect("checkpoints")
        .push(second);
    server.set_thread("thread", p);
    let full_diff = "orchestration.getFullThreadDiff";
    let turn_diff = "orchestration.getTurnDiff";
    server.register(full_diff, CallKind::Unary);
    server.register(turn_diff, CallKind::Unary);
    let answer = stored(Some(server.defer_reply(full_diff)));
    // Initially folded file headers fill the viewport before the requested file.
    let patch = (0..121)
        .map(|i| format!("diff --git a/{i}.rs b/{i}.rs\n@@ -1 +1 @@\n-old\n+added\n"))
        .chain(std::iter::once(
            "diff --git a/src/a.rs b/src/a.rs\n@@ -1 +1 @@\n-old\n+new\n".into(),
        ))
        .collect::<String>();
    let patch = if matches!(diffs, CheckpointDiffs::Truncated) {
        concat!(
            "diff --git a/src/a.rs b/src/a.rs\n@@ -1 +1 @@\n-old\n+complete_file\n",
            "diff --git a/src/large.rs b/src/large.rs\n@@ -1 +1 @@\n-old\n+complete_hunk\n",
            "@@ -9,3 +9,3 @@\n-old\n+partial\n\n[truncated]",
        )
        .to_owned()
    } else {
        patch
    };
    let full = json!({"fromTurnCount":0,"toTurnCount":1,"threadId":"thread","diff":patch});
    server.reply(full_diff, Ok(full.clone()));
    server.reply(
        turn_diff,
        Err(json!({
            "_tag":"OrchestrationGetTurnDiffError","message":"Checkpoint is missing."
        })),
    );

    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Demo));
    let nav = Navigator::new(Route::Thread(key.clone()));
    provide_context(nav);
    let keyboard = crate::keys::install(crate::state::panels::Panels::new(), signal(None));
    let palette = palette_controller();
    let host = PanelHost::new(Default::default(), |_| {});
    provide_context(host);
    let diff = diff_panel_runtime(&client);
    provide_context(diff.clone());
    let registry = PanelRegistry::new(vec![diff_panel_registration(diff, host)]);
    let pair = client.pair(server.pairing());
    let open = key.clone();
    spawner(
        async move {
            pair.await.expect("paired");
            client.open_thread(&open);
        }
        .boxed_local(),
    );
    let panel = host.panel(key.clone());
    let controls = view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .test_id("answer-diff")
                .on_press(move || {
                    if let Some(answer) = answer.replace(None) {
                        answer.send(Ok(full.clone())).expect("diff requested");
                    }
                })
                .child(text(t("Answer diff"))),
        )
        .child(
            nsh_base::button()
                .test_id("checkpoint-settings")
                .on_press(move || {
                    nav.open(Route::Settings(crate::state::nav::SettingsPage::General))
                })
                .child(text(t("Settings"))),
        )
        .child(
            nsh_base::button()
                .test_id("checkpoint-palette")
                .on_press(move || {
                    palette.dispatch(crate::screens::palette::UiAction::SetOpen(true))
                })
                .child(text(t("Command palette"))),
        )
        .child(
            view()
                .flex_1()
                .min_h(px(0.))
                .flex_row()
                .child(view().w(px(590.)).child(timeline(key.clone())))
                .child(
                    view()
                        .flex_1()
                        .app_class(move || {
                            crate::theme::tw(if panel.with(|p| p.is_open) {
                                "flex"
                            } else {
                                "hidden"
                            })
                        })
                        .child(right_panel_tabs(host, key, registry, view())),
                ),
        );
    crate::keys::bindings::keyboard_events(keyboard, command_palette(controls))
}

fn open_first_checkpoint(app: &mut Headless) {
    app.press("role:button[Expand all folders]")
        .expect("expand the checkpoint's files");
    app.wait_for("role:button[a.rs]")
        .expect("checkpoint file in timeline");
    app.press("role:button[a.rs]")
        .expect("open the file in Diff");
    app.wait_for("Loading checkpoint diff...")
        .expect("pending RPC");
    app.press("id:answer-diff")
        .expect("return the requested patch");
}

#[test]
fn checkpoint_file_opens_the_diff_and_turn_controls_step_through_checkpoints() {
    let mut app = start(Root::of::<CheckpointNavigation>());
    open_first_checkpoint(&mut app);
    app.wait_for("text:Turn 1").expect("selected first turn");
    app.wait_for("text:new")
        .expect("the opened file was revealed and unfolded");
    app.press("role:button[Next turn]")
        .expect("advance to turn two");
    app.wait_for("Latest turn").expect("selected latest turn");
    app.wait_for("text:/Checkpoint is missing/")
        .expect("typed checkpoint failure");
    app.press("role:button[Previous turn]")
        .expect("return to turn one");
    app.wait_for("text:Turn 1").expect("still on turn one");
    app.wait_for("role:button[Diff scope: Turn 1]")
        .expect("scope trigger reflects selection");
    app.press_key("mod+d").expect("close Diff");
    app.wait_for_gone("role:button[Diff scope: Turn 1]", nsh_testing::WAIT)
        .expect("Diff closes with the default shortcut");
    app.press_key("mod+d").expect("reopen Diff");
    app.wait_for("role:button[Diff scope: Turn 1]")
        .expect("reopens the same checkpoint");
}

#[test]
fn checkpoint_truncated_patch_keeps_complete_files_and_hunks_visible() {
    let mut app = start(Root::of::<TruncatedCheckpointNavigation>());
    open_first_checkpoint(&mut app);
    app.wait_for("This preview exceeds the size limit. Changes shown are incomplete.")
        .expect("the notice remains visible");
    app.wait_for("text:complete_file")
        .expect("the complete file before the cut is visible");
    app.wait_for("text:src/large.rs")
        .expect("the file has a complete hunk");
    app.press("role:button[Expand src/large.rs]")
        .expect("open the last retained file");
    app.wait_for("text:complete_hunk")
        .expect("its complete hunk is visible");
    assert!(!app.screen().shows("partial"));
}

#[test]
fn checkpoint_shortcut_stays_in_the_top_thread_route() {
    let mut app = start(Root::of::<CheckpointNavigation>());
    let scope = "role:button[Diff scope: Turn 1]";
    app.press("role:button[Open diff]")
        .expect("open the checkpoint Diff");
    app.wait_for(scope).expect("Diff is open");
    app.press("id:checkpoint-settings")
        .expect("push Settings over the thread");
    app.press_key("mod+d")
        .expect("press the shortcut on Settings");
    assert_eq!(
        app.screen().count(scope),
        Ok(1),
        "Settings must leave Diff open"
    );
}

#[test]
fn checkpoint_shortcut_keeps_the_diff_open_while_the_palette_is_open() {
    let mut app = start(Root::of::<CheckpointNavigation>());
    let scope = "role:button[Diff scope: Turn 1]";
    app.press("role:button[Open diff]")
        .expect("open the checkpoint Diff");
    app.wait_for(scope).expect("Diff is open");
    let palette = "role:combobox[Command palette]";
    app.press("id:checkpoint-palette")
        .expect("open the palette");
    app.wait_for(palette).expect("the palette has focus");
    app.press_key("mod+d")
        .expect("press the shortcut in the palette");
    app.press_key("escape").expect("close the palette");
    app.wait_for_gone(palette, nsh_testing::WAIT)
        .expect("the palette is gone");
    assert_eq!(
        app.screen().count(scope),
        Ok(1),
        "the palette must leave Diff open"
    );
}

#[test]
fn checkpoint_file_rows_reserve_the_same_chevron_space_as_folders() {
    let mut app = start(Root::of::<CheckpointNavigation>());
    app.press("role:button[Expand all folders]")
        .expect("expand the card");
    app.wait_for("role:button[a.rs]")
        .expect("the nested file is visible");
    let nodes = app.screen().layout_nodes();
    let label_x = |label| {
        nodes
            .iter()
            .find(|node| {
                node.text
                    .as_ref()
                    .is_some_and(|text| text.text.text == label)
            })
            .expect("changed-files label")
            .bounds
            .origin
            .x
    };
    assert_eq!(label_x("0.rs"), label_x("src"));
    assert_eq!(label_x("a.rs"), label_x("src") + px(14.));
}

const COMMENT_INPUT: &str = "id:citation-comment-input";
const COMPOSER_INPUT: &str = "id:composer-editor";
const CITATION_TEXT: &str = "Before 🦀 **selected words** after";

#[component]
fn CitationFixture() -> impl IntoElement {
    use crate::screens::{
        palette::{OpenDetail, command_palette, open_command_palette},
        thread::{citations::provide_thread_citations, composer::thread_composer},
    };
    use crate::ui::toast::{Position, toast_provider};
    use t3_client::thread_views::composer::citations::collect;
    use t3_contracts::orchestration_v2::OrchestrationV2TurnItem;
    use t3_contracts::rpc::RpcMethod;

    crate::theme::install(&Default::default());
    let tasks = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    server.set_shell(environment::shell(&[("thread", "Quotes")]));
    let mut p = projection();
    p["messages"] = json!([]);
    let item = json!({
        "id":"assistant-item","type":"assistant_message","threadId":"thread","runId":"first",
        "nodeId":null,"providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,
        "parentItemId":null,"ordinal":1,"status":"completed","title":null,"startedAt":AT,
        "completedAt":AT,"updatedAt":AT,"messageId":"assistant-message","text":CITATION_TEXT,
        "streaming":false
    });
    let visible = |item: Json, position: u32| {
        json!({
            "position":position,"visibility":"local","sourceThreadId":"thread",
            "sourceItemId":item["id"],"item":item
        })
    };
    let mut older = item.clone();
    older["id"] = json!("older-item");
    older["messageId"] = json!("older-message");
    older["text"] = json!("Prior assistant text");
    let mut sent = p["turnItems"][0].clone();
    let cite = |environment: &str, id: &str, text: &str| {
        let citation = serde_json::from_value(json!({
            "version":1,"environmentId":environment,"threadId":"thread","messageId":id,
            "text":text,"start":0,"end":text.len(),"prefix":"","suffix":""
        }))
        .expect("citation");
        t3_client::thread_views::composer::citations::serialize(&citation)
    };
    sent["text"] = json!(format!(
        "{} {} {} {}",
        cite("env", "older-message", "Prior assistant text"),
        cite("env", "missing-message", "Missing source"),
        cite("env", "first", "user message"),
        cite("other-environment", "assistant-message", "selected words")
    ));
    let mut older_user = sent.clone();
    older_user["id"] = json!("older-user-item");
    older_user["messageId"] = json!("older-user-message");
    older_user["text"] = json!("Prior user text");
    let response_citation = sample(
        r#"{"version":1,"environmentId":"env","threadId":"thread","messageId":"assistant-message","text":"main","start":5,"end":9,"prefix":"Open ","suffix":".rs now"}"#,
    );
    let response_record = t3_client::thread_views::composer::reply::response_context_record(
        serde_json::from_value(response_citation).unwrap(),
        t3_contracts::base_schemas::TurnItemId("assistant-item".into()),
        vec![t3_client::thread_views::composer::reply::ResponseSubagent {
            thread_id: ThreadId("subagent".into()),
            title: "Reviewed by Geometry".into(),
            environment_id: None,
        }],
    );
    sent["text"] = json!(format!(
        "{} [main](t3-context://v1/response/{})",
        sent["text"].as_str().unwrap(),
        response_record.context_id.0
    ));
    sent["context"] = json!({"version":1,"records":[response_record]});
    p["turnItems"] = json!([item, sent]);
    p["visibleTurnItems"] = json!([visible(item, 0), visible(sent, 1)]);
    let history_page = json!({
        "snapshotSequence":1,"items":[visible(older, 0), visible(older_user, 1)],"nextCursor":null,"hasMoreHistory":false
    });
    server.set_history_page("thread", "earlier", history_page.clone());
    server.stream_snapshot(t3_contracts::rpc::WsOrchestrationV2SubscribeThreadRpc::TAG, vec![
        json!({"kind":"snapshot","snapshotSequence":1,"projection":p,"historyCursor":"earlier","hasMoreHistory":true}),
        json!({"kind":"synchronized"}),
    ]);

    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let follow = client.clone();
    let observed = server.clone();
    let thread = key.clone();
    spawner(
        async move {
            follow.pair(server.pairing()).await.expect("paired");
            follow.open_thread(&thread);
        }
        .boxed_local(),
    );
    provide_context(Rt::new(
        store.clone(),
        Rc::new(client.clone()),
        Choice::Demo,
    ));
    let nav = Navigator::new(Route::Thread(key.clone()));
    provide_context(nav);
    provide_thread_citations(key.clone());
    let citations = ThreadCitations::for_thread(&key).unwrap();
    let caller = ThreadCitations::new(ThreadKey {
        thread: ThreadId("caller".into()),
        ..key.clone()
    });
    let cross_thread = caller.open_action();
    let normal_citation: t3_contracts::assistant_citations::AssistantCitation =
        serde_json::from_value(sample(r#"{"version":1,"environmentId":"env","threadId":"thread","messageId":"assistant-message","text":"selected words","start":10,"end":24,"prefix":"Before 🦀 ","suffix":" after"}"#)).unwrap();
    let save_probe = stored(None);
    let pencil_probe = stored(None::<ElementRef>);
    provide_context(
        crate::screens::thread::citation_editor::CitationEditorProbe {
            save: save_probe,
            pencil: pencil_probe,
        },
    );
    let projected = ThreadCitations::new(key.clone());
    bind_cited_history(
        key.clone(),
        computed(|| Shared(Rc::new(Timeline::default()))),
        projected.clone(),
    );
    let projected_citation: t3_contracts::assistant_citations::AssistantCitation =
        serde_json::from_value(sample(r#"{"version":1,"environmentId":"env","threadId":"thread","messageId":"older-user-message","text":"Prior user text","start":0,"end":15,"prefix":"","suffix":""}"#)).unwrap();
    let draft_key = key.clone();
    let drafts = client.composer_drafts();
    let changes = drafts.changes();
    let edit_drafts = drafts.clone();
    let edit_key = key.clone();
    let keyboard = KeyOptions {
        when: nsh_core::keymap::When::Always,
        for_focus: true,
        ..Default::default()
    };
    on_key_with("f9", keyboard, move |_| {
        let current = edit_drafts.view(&edit_key);
        edit_drafts
            .set_prompt(
                &edit_key,
                format!("{} replacement draft", current.prompt),
                current.cursor,
            )
            .expect("controlled rewrite");
    });
    on_key_with("alt+p", keyboard, move |_| {
        pencil_probe.get().expect("mounted pencil").focus();
    });
    let stale_drafts = drafts.clone();
    let stale_key = key.clone();
    on_key_with("alt+s", keyboard, move |_| {
        let current = stale_drafts.view(&stale_key);
        stale_drafts
            .set_prompt(
                &stale_key,
                format!("{} replacement draft", current.prompt),
                current.cursor,
            )
            .unwrap();
        save_probe.get().expect("mounted citation editor")();
    });
    let jump = normal_citation.clone();
    on_key_with("f10", keyboard, move |_| cross_thread(&jump));
    let foreign = t3_contracts::assistant_citations::AssistantCitation {
        thread_id: ThreadId("foreign".into()),
        ..normal_citation.clone()
    };
    let attempted = signal(None);
    let insert = citations.insert;
    on_key_with("ctrl+f10", keyboard, move |_| {
        attempted.set(Some(insert.get().expect("mounted")(&foreign)));
    });
    on_key_with("ctrl+f11", keyboard, move |_| {
        attempted.set(Some(insert.get().expect("mounted")(&normal_citation)));
    });
    let composer_mounted = signal(true);
    on_key_with("f7", keyboard, move |_| {
        composer_mounted.update(|mounted| *mounted = !*mounted)
    });
    let losing_store = store.clone();
    let losing_key = key.clone();
    on_key_with("f6", keyboard, move |_| {
        let generation = losing_store.snapshot().environments[&losing_key.environment].session;
        losing_store.update_thread(&losing_key, generation, |thread| {
            thread.history.cursor = Some("unavailable".into());
            true
        });
    });
    let recovering_store = store.clone();
    let recovering_key = key.clone();
    let history = observed.clone();
    on_key_with("f5", keyboard, move |_| {
        history.set_history_page("thread", "unavailable", history_page.clone());
        let generation =
            recovering_store.snapshot().environments[&recovering_key.environment].session;
        recovering_store.update_thread(&recovering_key, generation, |thread| {
            thread.error = Some("A past stream error".into());
            true
        });
    });
    let pending_key = key.clone();
    let pending_store = store.clone();
    let pending_client = client.clone();
    let show_question = move || {
        let generation = pending_store.snapshot().environments[&pending_key.environment].session;
        pending_store.update_thread(&pending_key, generation, |thread| {
            let projection = Rc::make_mut(thread.projection.as_mut().expect("projection"));
            projection.runtime_requests.push(serde_json::from_value(json!({
                "id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
                "kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":AT,"resolvedAt":null
            })).unwrap());
            projection.turn_items.push(serde_json::from_value(json!({
                "type":"user_input_request","id":"input-item","threadId":"thread","runId":null,"providerThreadId":"pt",
                "nodeId":"node","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
                "ordinal":3,"status":"running","title":null,"startedAt":null,"completedAt":null,
                "updatedAt":AT,"requestId":"request","questions":[{"id":"scope","header":"Scope",
                "question":"Which scope?","initialAnswer":"answer seed",
                "options":[{"label":"First","description":"First scope","value":"a"}]}]
            })).unwrap());
            true
        });
        assert!(
            pending_client
                .pending_user_input(&pending_key)
                .view()
                .is_some()
        );
    };
    let show = show_question.clone();
    on_key_with("f4", keyboard, move |_| show());
    let show = show_question.clone();
    on_key_with("alt+shift+q", keyboard, move |_| {
        show();
        save_probe.get().expect("mounted citation editor")();
    });
    let normal_drafts = drafts.clone();
    let normal_key = key.clone();
    on_key_with("alt+q", keyboard, move |_| {
        let draft = normal_drafts.view(&normal_key);
        normal_drafts
            .set_prompt(
                &normal_key,
                format!("{} protected tail", draft.prompt),
                draft.cursor,
            )
            .unwrap();
        show_question();
    });
    let before_tab = element_ref();
    let after_tab = signal(false);
    on_key_with("alt+j", keyboard, move |_| before_tab.focus());
    on_key_with("f3", keyboard, move |_| {
        nav.open(Route::Settings(crate::state::nav::SettingsPage::General));
    });
    on_key_with("f2", keyboard, move |_| {
        open_command_palette(OpenDetail {
            open: None,
            query: None,
            linked_threads: None,
        });
    });
    let prompt = signal(String::new());
    let active_prompt = signal(String::new());
    crate::runtime::tasks::watch(async move {
        let mut changes = changes;
        while changes.next().await.is_some() {
            prompt.set(
                drafts
                    .view_key(&drafts.thread_draft_key(&draft_key))
                    .prompt
                    .to_string(),
            );
            active_prompt.set(drafts.view(&draft_key).prompt.to_string());
        }
    });
    let source_key = key.clone();
    let replace = move |text: &str| {
        let generation = store.snapshot().environments[&source_key.environment].session;
        store.update_thread(&source_key, generation, |state| {
            let projection = Rc::make_mut(state.projection.as_mut().expect("thread loaded"));
            if let OrchestrationV2TurnItem::AssistantMessage(assistant) =
                &mut projection.visible_turn_items[0].item
            {
                assistant.text = text.into();
            }
            true
        });
    };
    let change_source = replace.clone();
    on_key_with("f8", keyboard, move |_| {
        change_source("Change 🦀 **selected words** after")
    });
    let change_source = replace.clone();
    on_key_with("f1", keyboard, move |_| {
        change_source(
            "```txt\nfirst code line\nsecond code line\n```\n\n| First column | Second column |\n| --- | --- |\n| paragraph A | paragraph B |",
        )
    });
    let change_source = replace.clone();
    on_key_with("alt+l", keyboard, move |_| {
        change_source(&long_citation_selection());
    });
    let change_source = replace.clone();
    on_key_with("alt+k", keyboard, move |_| {
        change_source("Open `src/main.rs` now");
    });
    let original = key.clone();
    toast_provider(
        command_palette(
            view()
                .w_full()
                .h_full()
                .child(
                    view()
                        .flex_row()
                        .child(
                            nsh_base::button()
                                .element_ref(&before_tab)
                                .on_press(|| {})
                                .child(text(t("Before tab"))),
                        )
                        .child(
                            nsh_base::button()
                                .on_press(move || after_tab.set(true))
                                .child(text(t("After tab"))),
                        ),
                )
                .child(text(move || {
                    if after_tab.get() {
                        "Next tab stop activated"
                    } else {
                        ""
                    }
                }))
                .child(text(move || {
                    if prompt.get().ends_with(" protected tail") {
                        "Normal draft tail retained"
                    } else {
                        ""
                    }
                }))
                .child(view().test_id("citation-blank").h(px(25.0)).on_press(|| {}))
                .child(
                    nsh_base::button()
                        .test_id("change-citation-source")
                        .on_press(move || replace("Before 🦀 replacement after"))
                        .child(text(t("Replace source"))),
                )
                .child(
                    view()
                        .flex_1()
                        .min_h(px(200.0))
                        .child(timeline(key.clone())),
                )
                .child(dynamic(move || {
                    composer_mounted.get().then(|| {
                        let key = key.clone();
                        let client = client.clone();
                        untracked(|| thread_composer(client, key))
                    })
                }))
                .child(
                    nsh_base::button()
                        .test_id("check-cited-user-page")
                        .on_press(move || {
                            projected
                                .request
                                .set(Some(Rc::new(projected_citation.clone())))
                        })
                        .child(text(t("Load a cited user page"))),
                )
                .child(
                    nsh_base::button()
                        .test_id("check-cited-page")
                        .on_press(move || {
                            let calls = observed.calls("thread.history");
                            assert!(!calls.is_empty());
                            assert!(
                                calls
                                    .iter()
                                    .all(|call| call["throughEntryId"] == "older-message"),
                                "{calls:?}"
                            );
                        })
                        .child(text(t("Check cited page"))),
                )
                .child(text(move || {
                    if nav.top() == Route::Thread(original.clone()) {
                        "Original thread"
                    } else {
                        "Changed thread"
                    }
                }))
                .child(text(move || match attempted.get() {
                    Some(true) => "Probe citation inserted",
                    Some(false) => "Probe citation refused",
                    None => "",
                }))
                .child(text(move || {
                    format!("Active prompt: {}", active_prompt.get())
                }))
                .child(text(move || {
                    let quotes = collect(&prompt.get());
                    quotes.first().map_or_else(
                        || "No citation in draft".to_owned(),
                        |quote| {
                            let c = &quote.citation;
                            format!(
                                "Draft quote {} {} {} {} {}",
                                c.message_id.0,
                                c.start,
                                c.end,
                                c.text,
                                c.comment
                                    .as_ref()
                                    .and_then(Option::as_deref)
                                    .unwrap_or_default()
                            )
                        },
                    )
                })),
        ),
        Position::BottomRight,
    )
}

fn start_citation_fixture() -> Headless {
    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1000.0), px(720.0)),
        ..EngineConfig::new(Root::of::<CitationFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    let mut app = Headless::start(config).expect("citation fixture");
    app.wait_for("Before 🦀 selected words after")
        .expect("assistant response");
    app
}

// Headless NSH simulates inputs, but doesn't synthesize native selectable-view
// events from a drag. Feed the platform event at the mounted selectable scope.
fn citation_selection(app: &mut Headless, start: Option<u32>, selected: &str) {
    use nsh_core::PayloadValue;
    let id = app
        .screen()
        .id("id:assistant-citation-source")
        .expect("selectable source");
    // GTK and the web send exactly these two fields, with no page bounds.
    let mut payload = vec![("text", PayloadValue::Str(selected.into()))];
    if let Some(start) = start {
        payload.push(("start", PayloadValue::Number(f64::from(start))));
    }
    app.engine().control().dispatch_event(
        id,
        EventKind::SelectionChange,
        EventPayload::Map(payload),
    );
    app.next_frame(std::time::Duration::from_secs(2))
        .expect("selection frame");
}

#[test]
fn citation_selection_comments_and_source_jump_are_bound_to_the_mounted_message() {
    let mut app = start_citation_fixture();
    citation_selection(&mut app, None, "selected words");
    assert!(!app.screen().matches("id:assistant-selection-cite").unwrap());
    citation_selection(&mut app, Some(0), "selected words");
    assert!(!app.screen().matches("id:assistant-selection-cite").unwrap());
    citation_selection(&mut app, Some(10), "selected words");
    app.wait_for("id:assistant-selection-cite")
        .expect("Cite opens on exact selection");
    app.press_key("tab").expect("focus Cite");
    app.press_key("enter").expect("activate Cite");
    app.wait_for("id:citation-comment-input")
        .expect("comment opens");
    app.wait_for("Draft quote assistant-message 10 24 selected words ")
        .expect("scoped UTF-16 quote");
    app.type_text(COMMENT_INPUT, "Check")
        .expect("comment draft");
    app.press_key("shift+enter").expect("newline");
    app.press_key("enter").expect("save");
    app.wait_for("Draft quote assistant-message 10 24 selected words Check")
        .expect("saved comment");
    app.wait_for_gone(
        "id:citation-comment-input",
        std::time::Duration::from_secs(2),
    )
    .unwrap();

    app.press("id:citation-comment-trigger")
        .expect("comment button");
    app.wait_for("id:citation-comment-input")
        .expect("comment reopens");
    assert_eq!(
        app.screen().input_text(COMMENT_INPUT).unwrap(),
        Some("Check")
    );
    app.type_text(COMMENT_INPUT, " again")
        .expect("changed comment");
    app.press("id:citation-blank").expect("click a blank view");
    app.wait_for("Draft quote assistant-message 10 24 selected words Check again")
        .expect("outside press commits");
    app.wait_for_gone(
        "id:citation-comment-input",
        std::time::Duration::from_secs(2),
    )
    .unwrap();

    app.press("role:button[View cited assistant text: Check again]")
        .expect("jump to source");
    let screen = app.screen();
    assert!(
        screen
            .span_style("id:assistant-citation-source >> text:selected words")
            .unwrap()
            .background
            .is_some()
    );
    assert!(
        screen
            .span_style("id:assistant-citation-source >> text:after")
            .unwrap()
            .background
            .is_none()
    );
    app.press("id:change-citation-source")
        .expect("edit the source through the store");
    app.wait_for("Before 🦀 replacement after")
        .expect("new assistant response");
    assert!(
        app.screen()
            .span_style("id:assistant-citation-source >> text:replacement")
            .unwrap()
            .background
            .is_none()
    );
    app.press("role:button[View cited assistant text: Check again]")
        .expect("jump after an edit");
    app.wait_for("The quoted text has changed")
        .expect("honest fallback");
}

#[test]
fn citation_escape_cancels_the_new_atom_and_keeps_the_original_draft() {
    let mut app = start_citation_fixture();
    app.type_text(COMPOSER_INPUT, "Existing draft")
        .expect("type original draft");
    citation_selection(&mut app, Some(10), "selected words");
    app.press("id:assistant-selection-cite").expect("Cite");
    app.wait_for("id:citation-comment-input")
        .expect("comment opens");
    app.type_text(COMMENT_INPUT, "Discard me")
        .expect("comment edit");
    app.press_key("escape").expect("cancel");
    app.wait_for("No citation in draft")
        .expect("new citation removed");
    assert!(
        app.screen()
            .matches("id:composer-editor >> text:Existing draft")
            .unwrap()
    );
    assert!(!app.screen().matches("id:citation-comment-input").unwrap());
}

#[test]
fn citation_sent_chip_loads_the_exact_page_and_reports_unavailable_sources() {
    let mut app = start_citation_fixture();
    app.wait_for("id:sent-assistant-citation")
        .expect("sent chips");
    app.press("role:button[Go to quoted response: user message]")
        .expect("wrong role");
    app.wait_for("The citation does not refer to an assistant response")
        .expect("role notice");
    app.press("role:button[Go to quoted response: Prior assistant text]")
        .expect("older citation");
    app.wait_for("id:assistant-citation-source >> text:Prior assistant text")
        .expect("earlier assistant row");
    assert!(
        app.screen()
            .span_style("id:assistant-citation-source >> text:Prior assistant text")
            .unwrap()
            .background
            .is_some()
    );
    app.press("id:check-cited-page")
        .expect("history asked for the cited message");
    app.press("role:button[Go to quoted response: Missing source]")
        .expect("missing citation");
    app.wait_for("The cited response is unavailable")
        .expect("missing source notice");
    app.press("role:button[Go to quoted response: selected words]")
        .expect("citation from an unknown environment");
    assert!(app.screen().shows("Original thread"));
    assert!(
        app.screen()
            .span_style("id:assistant-citation-source >> text:selected words")
            .unwrap()
            .background
            .is_none()
    );
}

#[test]
fn citation_stale_selection_and_comment_cannot_modify_a_replacement() {
    let mut app = start_citation_fixture();
    citation_selection(&mut app, Some(10), "selected words");
    app.wait_for("id:assistant-selection-cite").unwrap();
    app.press_key("f8")
        .expect("edit the source behind the selection");
    app.wait_for("Change 🦀 selected words after").unwrap();
    app.press("id:assistant-selection-cite")
        .expect("try the stale selection");
    assert!(!app.screen().matches("id:citation-comment-input").unwrap());
    assert!(app.screen().shows("No citation in draft"));

    citation_selection(&mut app, Some(10), "selected words");
    app.press("id:assistant-selection-cite")
        .expect("cite the new selection");
    app.wait_for("id:citation-comment-input").unwrap();
    app.type_text(COMMENT_INPUT, "Stale comment").unwrap();
    app.press_key("f9").expect("replace the composer draft");
    app.wait_for_gone(
        "id:citation-comment-input",
        std::time::Duration::from_secs(2),
    )
    .unwrap();
    assert!(
        app.screen()
            .shows("Draft quote assistant-message 10 24 selected words")
    );
    assert!(
        app.screen()
            .span_style("id:composer-editor >> text:replacement draft")
            .is_ok()
    );
}

#[test]
fn citation_capture_requires_the_native_offset_and_its_exact_text() {
    use crate::screens::thread::{blocks::flatten::BlockId, citations::CitationDocument};
    use t3_contracts::base_schemas::MessageId;

    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let block = BlockId {
        message_id: "assistant-row".into(),
        index: 1,
    };
    let id = MessageId("assistant-message".into());
    let mut document = CitationDocument::default();
    document.add(block.clone(), "Before 🦀 selected words after");
    let mut selection = nsh_core::element::TextSelectionEvent::default();
    selection.text = "selected words".into();

    assert!(
        document
            .capture(&key, id.clone(), &block, &selection)
            .is_none()
    );
    selection.start = Some(0);
    assert!(
        document
            .capture(&key, id.clone(), &block, &selection)
            .is_none()
    );
    selection.start = Some(8); // Half of the crab's UTF-16 surrogate pair.
    assert!(
        document
            .capture(&key, id.clone(), &block, &selection)
            .is_none()
    );
    selection.start = Some(10);
    let quote = document
        .capture(&key, id, &block, &selection)
        .expect("exact source");
    assert_eq!((quote.start, quote.end), (10, 24));
    assert_eq!(quote.prefix, "Before 🦀 ");
}

fn open_selected_comment(app: &mut Headless) {
    citation_selection(app, Some(10), "selected words");
    app.wait_for("id:assistant-selection-cite")
        .expect("Cite toolbar");
    app.press("id:assistant-selection-cite").expect("Cite");
    app.wait_for(COMMENT_INPUT).expect("comment editor");
}

#[test]
fn citation_code_lines_and_table_cells_share_their_selection_scopes() {
    let mut app = start_citation_fixture();
    app.press_key("f1").unwrap();
    app.wait_for("text:second code line").unwrap();
    app.wait_for("role:table").unwrap();
    for selector in [
        "text:first code line",
        "text:second code line",
        "role:table",
        "role:table >> text:paragraph A",
        "role:table >> text:paragraph B",
    ] {
        assert!(
            app.screen().in_selectable_view(selector).unwrap(),
            "{selector}"
        );
    }
}

#[test]
fn citation_native_prose_offsets_align_across_markers_breaks_and_decorated_links() {
    use crate::screens::thread::{
        blocks::flatten::BlockId,
        citations::CitationDocument,
        markdown::links::{MarkdownLinkContext, MarkdownLinkPlugin},
    };
    use nsh_base::text_view::Parser;
    use t3_contracts::base_schemas::MessageId;

    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let block = BlockId {
        message_id: "row".into(),
        index: 0,
    };
    let links = MarkdownLinkPlugin {
        context: MarkdownLinkContext {
            cwd: Some(Rc::from("/repo")),
            ..Default::default()
        },
    };
    for (source, start, selected, expected) in [
        ("- first\n- second", 8, "second", Some("second")),
        ("1. first\n2. second", 9, "second", Some("second")),
        (
            "> [!NOTE]\n> Watch out",
            0,
            "i\tWatch out",
            Some("Watch out"),
        ),
        ("> first\n>\n> second", 6, "second", Some("second")),
        (
            "> first\n>\n> second",
            0,
            "first\nsecond",
            Some("first\n\nsecond"),
        ),
        ("- [x] Task done", 0, "✓\tTask done", Some("Task done")),
        ("> [!NOTE]\n> Use i only", 0, "i", None),
        ("> [!NOTE]\n> Use i only", 1, "i", None),
        ("> [!NOTE]\n> Use i only", 1, "\u{fffc}i", None),
        ("Open `src/a.rs` later", 0, "Open  later", None),
        ("- word\n- word", 2, "word", None),
    ] {
        let mut parsed = Parser::new().markdown(source);
        links.decorate_document(&mut parsed);
        let mut document = CitationDocument::default();
        document.add_markdown(block.clone(), &parsed);
        let mut selection = TextSelectionEvent::default();
        selection.text = selected.into();
        selection.start = Some(start);
        let capture = document.capture(&key, MessageId("m".into()), &block, &selection);
        assert_eq!(
            capture.as_ref().map(|quote| quote.text.as_str()),
            expected,
            "{source}"
        );
        if let Some(capture) = capture {
            let mark = document
                .resolve(&capture)
                .expect("the captured text resolves in the same cell");
            assert_eq!(&mark.rendered[mark.range], expected.unwrap());
        }
    }
}

const BULLET_SOURCE: &str = "- first item\n- second item";
const ORDERED_SOURCE: &str = "1. first item\n2. second item";
const LOOSE_LIST_SOURCE: &str = "- first item\n\n  extra paragraph\n\n- second item";
const REPEATED_START_SOURCE: &str = "- token\n- token";
const REPEATED_LIST_SOURCE: &str =
    "- Client: validates the token before sending\n- Server: validates the token on receipt";

#[component]
fn CitationListSelectionFixture() -> impl IntoElement {
    crate::theme::install(&Default::default());
    view().children(
        [
            ("bullets", BULLET_SOURCE),
            ("ordered", ORDERED_SOURCE),
            ("loose", LOOSE_LIST_SOURCE),
            ("repeated", REPEATED_LIST_SOURCE),
            ("repeated-start", REPEATED_START_SOURCE),
        ]
        .into_iter()
        .map(|(id, source)| {
            view()
                .test_id(id)
                .child(nsh_base::text_view().markdown(source).selectable(true))
        }),
    )
}

/// Reconstruct the selectable text order and frames from the mounted NSH subtree.
struct MountedCitationTexts(Vec<nsh_testing::LayoutText>);

impl MountedCitationTexts {
    fn read(screen: &nsh_testing::Screen, scope: &str) -> Self {
        let id = screen.id(scope).unwrap();
        let mut descendants = std::collections::BTreeSet::from([id]);
        let mut texts = Vec::new();
        for node in screen.layout_nodes() {
            if !node.hidden && descendants.contains(&node.parent) {
                descendants.insert(node.id);
                if let Some(text) = node.text
                    && text.text.selectable != Some(false)
                {
                    texts.push(text);
                }
            }
        }
        Self(texts)
    }
}

impl nsh_core::selection::SelectionTexts for MountedCitationTexts {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn content(&self, i: usize) -> &str {
        &self.0[i].text.text
    }

    fn copied(&self, i: usize, range: std::ops::Range<u32>) -> String {
        self.0[i].text.copied_text(range)
    }

    fn frame(&self, i: usize) -> Bounds<Points> {
        self.0[i].content
    }

    fn offset_at(&self, _: usize, _: Point<Points>) -> u32 {
        unreachable!("the probe uses explicit selection positions")
    }
}

fn capture_prose_probe(
    parsed: &nsh_base::text_view::Document,
    from: u32,
    selected: &str,
) -> t3_contracts::assistant_citations::AssistantCitation {
    use crate::screens::thread::{blocks::flatten::BlockId, citations::CitationDocument};
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let block = BlockId {
        message_id: "row".into(),
        index: 0,
    };
    let mut document = CitationDocument::default();
    document.add_markdown(block.clone(), parsed);
    let mut event = TextSelectionEvent::default();
    event.start = Some(from);
    event.text = selected.into();
    document
        .capture(
            &key,
            t3_contracts::base_schemas::MessageId("m".into()),
            &block,
            &event,
        )
        .unwrap_or_else(|| {
            panic!(
                "selection {selected:?} at {from} in {:?}",
                parsed.plain_text()
            )
        })
}

#[test]
fn citation_capture_uses_the_mounted_list_copy_order_and_item_offsets() {
    use nsh_base::text_view::Parser;
    use nsh_core::selection::{SelectionModel, SelectionTexts, TextPosition};

    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::of::<CitationListSelectionFixture>())
    })
    .unwrap();
    app.first_render().unwrap();
    let bullets = MountedCitationTexts::read(app.screen(), "id:bullets");
    let ordered = MountedCitationTexts::read(app.screen(), "id:ordered");
    let repeated = MountedCitationTexts::read(app.screen(), "id:repeated");
    let mut model = SelectionModel::default();
    let parser = Parser::new();
    let bullets_doc = parser.markdown(BULLET_SOURCE);
    assert_eq!(
        (0..bullets.len())
            .map(|i| bullets.content(i))
            .collect::<Vec<_>>(),
        ["first item", "•", "second item", "•"]
    );
    model.select_all(&bullets);
    assert_eq!(model.text(&bullets), "first item\t•\nsecond item\t•");
    let quote = capture_prose_probe(
        &bullets_doc,
        model.start_offset(&bullets),
        &model.text(&bullets),
    );
    assert_eq!(quote.text, "first item\nsecond item");

    for (mounted, source, expected_copy) in [
        (&bullets, BULLET_SOURCE, "item\t•\nsecond"),
        (&ordered, ORDERED_SOURCE, "item\t1.\nsecond"),
    ] {
        model.select_range(mounted, TextPosition::new(0, 6), TextPosition::new(2, 6));
        assert_eq!(model.text(mounted), expected_copy);
        let quote = capture_prose_probe(
            &parser.markdown(source),
            model.start_offset(mounted),
            &model.text(mounted),
        );
        assert_eq!((quote.text.as_str(), quote.start), ("item\nsecond", 6));
    }
    model.select_range(&bullets, TextPosition::new(2, 0), TextPosition::new(2, 11));
    let quote = capture_prose_probe(
        &bullets_doc,
        model.start_offset(&bullets),
        &model.text(&bullets),
    );
    assert_eq!((quote.text.as_str(), quote.start), ("second item", 11));

    for (item, prefix) in [(0, "Client: "), (2, "Server: ")] {
        model.select_range(
            &repeated,
            TextPosition::new(item, 8),
            TextPosition::new(item, 27),
        );
        let quote = capture_prose_probe(
            &parser.markdown(REPEATED_LIST_SOURCE),
            model.start_offset(&repeated),
            &model.text(&repeated),
        );
        assert_eq!(quote.text, "validates the token");
        assert!(quote.prefix.ends_with(prefix), "{}", quote.prefix);
    }
}

#[test]
fn citation_capture_strips_list_markers_on_separate_native_lines() {
    use nsh_base::text_view::Parser;
    use nsh_core::selection::SelectionModel;
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::of::<CitationListSelectionFixture>())
    })
    .unwrap();
    app.first_render().unwrap();
    let mounted = MountedCitationTexts::read(app.screen(), "id:loose");
    let mut model = SelectionModel::default();
    model.select_all(&mounted);
    let copy = model.text(&mounted);
    assert_eq!(copy, "first item\nextra paragraph\n•\nsecond item\t•");
    let quote = capture_prose_probe(&Parser::new().markdown(LOOSE_LIST_SOURCE), 0, &copy);
    assert_eq!(quote.text, "first item\nextra paragraph\nsecond item");
}

#[test]
fn citation_capture_keeps_web_start_of_item_offsets_for_repeated_text() {
    use nsh_base::text_view::Parser;
    use nsh_core::selection::{SelectionModel, TextPosition};
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::of::<CitationListSelectionFixture>())
    })
    .unwrap();
    app.first_render().unwrap();
    let mounted = MountedCitationTexts::read(app.screen(), "id:repeated-start");
    let mut model = SelectionModel::default();
    model.select_range(&mounted, TextPosition::new(2, 0), TextPosition::new(2, 5));
    let from = model.start_offset(&mounted);
    assert_eq!(from, 8);
    // The web prefix ends at the previous item's marker before it adds a newline.
    let quote = capture_prose_probe(
        &Parser::new().markdown(REPEATED_START_SOURCE),
        from - 1,
        &model.text(&mounted),
    );
    assert_eq!(
        (quote.text.as_str(), quote.start, quote.prefix.as_str()),
        ("token", 6, "token ")
    );
}

#[test]
fn citation_capture_preserves_occurrences_in_plain_prose_and_file_chips() {
    use crate::screens::thread::markdown::links::{MarkdownLinkContext, MarkdownLinkPlugin};
    use nsh_base::text_view::{MarkdownOptions, Parser};
    let links = MarkdownLinkPlugin {
        context: MarkdownLinkContext {
            cwd: Some(Rc::from("/repo")),
            ..Default::default()
        },
    };
    for (source, copy, selected, expected_prefix) in [
        (
            "The parser validates input before the parser runs. See `src/main.rs`.",
            "The parser validates input before the parser runs. See .",
            "parser",
            "The ",
        ),
        (
            "Open `src/main.rs` to inspect the main loop.",
            "Open  to inspect the main loop.\tmain.rs",
            "main",
            "Open main.rs to inspect the ",
        ),
        (
            "- Look at this\n- Run a test",
            "Look at this\t•\nRun a test\t•",
            "at",
            "Look ",
        ),
    ] {
        let mut parsed = Parser::new()
            .options(MarkdownOptions {
                math: true,
                ..Default::default()
            })
            .markdown(source);
        links.decorate_document(&mut parsed);
        let from = copy.find(selected).unwrap();
        let quote = capture_prose_probe(
            &parsed,
            copy[..from].encode_utf16().count() as u32,
            selected,
        );
        assert_eq!(quote.text, selected);
        assert!(
            quote.prefix.ends_with(expected_prefix),
            "{source}: {:?}",
            quote.prefix
        );
    }
}

const STOPGAP_MARKDOWN: &[(&str, &str)] = &[
    (
        "thread-auto",
        "See <t3-thread://v1/abc>: `a/ab.rs` or `b/ab.rs`.",
    ),
    (
        "thread-url-label",
        "See [t3-thread://v1/abc](t3-thread://v1/abc): `a/ab.rs` or `b/ab.rs`.",
    ),
    (
        "thread-web-auto",
        "See <https://app.t3.codes/threads/env/abc>: `a/ab.rs` or `b/ab.rs`.",
    ),
    ("footnote-one", "> Note[^1] aaa\n>\n> [^1]: body"),
    (
        "footnote-two",
        "> Note[^1][^2] foo foo\n>\n> [^1]: first\n> [^2]: second",
    ),
    (
        "image-empty-alt",
        "> Header\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> aa",
    ),
    (
        "image-four",
        "> A\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> B\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> C\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> D\n>\n> ![](http://127.0.0.1:9/a.png)\n>\n> foo foo",
    ),
    (
        "image-alt",
        "Header\n\n![alt](http://127.0.0.1:9/a.png)\n\naa",
    ),
    (
        "image-html",
        "Header\n\n<img src=\"http://127.0.0.1:9/a.png\">\n\naa",
    ),
    (
        "image-fallback",
        "Check ![](local.png): `a/seventeen_char.rs` or `b/seventeen_char.rs`.",
    ),
    ("quote-empty", "> Header\n>\n> >\n>\n> aa"),
    (
        "quote-four",
        "> A\n>\n> >\n>\n> B\n>\n> >\n>\n> C\n>\n> >\n>\n> D\n>\n> >\n>\n> foo foo",
    ),
    ("alert-empty", "Header\n\n> [!NOTE]\n\naa"),
    ("item-empty", "-\n- aa"),
    (
        "table-chip",
        "> | Col |\n> | --- |\n> | `a/b.rs` |\n>\n> aa",
    ),
    (
        "table-four",
        "> | Col |\n> | --- |\n> | `a/b.rs` |\n> | `c/d.rs` |\n> | `e/f.rs` |\n> | `g/h.rs` |\n>\n> foo foo",
    ),
    ("heading-unsafe", "# aa [phone](tel:5550123)"),
    ("list-unsafe", "- aa [phone](tel:5550123)"),
    ("link-child-unsafe", "aa [![](local.png)](#anchor)"),
    ("html-rule", "Header\n\n<hr>\n\naa"),
    ("rule", "Header\n\n---\n\naa"),
    (
        "rules",
        "A\n\n---\n\nB\n\n---\n\nC\n\n---\n\nD\n\n---\n\nfoo foo",
    ),
    (
        "inline-math",
        "Check $x + 1$: `a/barbaz.rs` or `b/barbaz.rs`.",
    ),
    ("display-math", "$$\na\n$$\n\nhello hello"),
    (
        "details",
        "<details open><summary>Header</summary>\n\nHidden body\n</details>",
    ),
    ("external", "Visit **[OpenAI](https://openai.com)** today."),
    (
        "descriptive-file",
        "See [the guide](/repo/docs/guide.md) and check the guide again.",
    ),
    (
        "nested-table",
        "See the table.\n\n| Topic |\n| --- |\n| [OpenAI](https://openai.com) |",
    ),
];

fn stopgap_link_context() -> crate::screens::thread::markdown::links::MarkdownLinkContext {
    crate::screens::thread::markdown::links::MarkdownLinkContext {
        cwd: Some(Rc::from("/repo")),
        ..Default::default()
    }
}

#[derive(Clone, PartialEq, Props)]
struct StopgapFixtureProps {
    source: String,
}

#[component]
fn CitationStopgapFixture(props: StopgapFixtureProps) -> impl IntoElement {
    use crate::screens::thread::markdown::base::{ChatMarkdownSettings, chat_markdown};
    crate::theme::install(&Default::default());
    provide_context(stopgap_link_context());
    provide_context(ChatMarkdownSettings {
        math_enabled: computed(|| true),
    });
    view()
        .test_id("citation-stopgap-probe")
        .child(chat_markdown(move || props.source.clone(), || false))
}

fn assert_mounted_citation_declined(scope: &str, run_text: &str, quote: &str, offsets: &[u32]) {
    use crate::screens::thread::{
        blocks::flatten::BlockId,
        citations::{CitationDocument, CitationMark, mark_document},
        markdown::{base::parse_chat_markdown, links::MarkdownLinkPlugin},
    };
    use nsh_core::selection::{SelectionModel, SelectionTexts, TextPosition};
    use t3_client::thread_views::composer::reply::{
        create_assistant_text_selector, resolve_assistant_text,
    };
    use t3_contracts::{assistant_citations::AssistantCitation, base_schemas::MessageId};

    let source = STOPGAP_MARKDOWN
        .iter()
        .find(|(id, _)| *id == scope)
        .unwrap()
        .1;
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1000.0), px(900.0)),
        ..EngineConfig::new(Root::new::<CitationStopgapFixture>(move || {
            StopgapFixtureProps {
                source: source.into(),
            }
        }))
    })
    .unwrap();
    app.first_render().unwrap();
    let texts = MountedCitationTexts::read(app.screen(), "id:citation-stopgap-probe");
    let mut parsed = parse_chat_markdown(source, false, true, &Default::default());
    MarkdownLinkPlugin {
        context: stopgap_link_context(),
    }
    .decorate_document(&mut parsed);
    let block = BlockId {
        message_id: "row".into(),
        index: 0,
    };
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let id = MessageId("message".into());
    let mut document = CitationDocument::default();
    document.add_markdown(block.clone(), &parsed);
    let mut observed = Vec::new();
    let mut model = SelectionModel::default();
    for index in 0..texts.len() {
        let run = texts.content(index);
        if !run.contains(run_text) {
            continue;
        }
        for (byte, _) in run.match_indices(quote) {
            let from = run[..byte].encode_utf16().count() as u32;
            let to = from + quote.encode_utf16().count() as u32;
            assert!(model.select_range(
                &texts,
                TextPosition::new(index, from),
                TextPosition::new(index, to)
            ));
            let mut event = TextSelectionEvent::default();
            event.start = Some(model.start_offset(&texts));
            event.text = model.text(&texts);
            assert_eq!(event.text, quote, "{scope}");
            observed.push(event.start.unwrap());
            assert!(
                document.capture(&key, id.clone(), &block, &event).is_none(),
                "{scope} at {:?}",
                event.start
            );
        }
    }
    assert_eq!(observed, offsets, "{scope}");

    let rendered = parsed.plain_text();
    assert!(rendered.contains(quote));
    for (from, _) in rendered.match_indices(quote) {
        let to = from + quote.len();
        let selector = create_assistant_text_selector(
            &rendered,
            rendered[..from].encode_utf16().count(),
            rendered[..to].encode_utf16().count(),
        )
        .unwrap();
        let saved = AssistantCitation {
            version: 1,
            environment_id: key.environment.clone(),
            thread_id: key.thread.clone(),
            message_id: id.clone(),
            text: selector.text,
            comment: None,
            start: selector.start as u64,
            end: selector.end as u64,
            prefix: selector.prefix,
            suffix: selector.suffix,
        };
        assert_eq!(resolve_assistant_text(&rendered, &saved), Some(from..to));
        assert!(
            document.resolve(&saved).is_none(),
            "saved citation in {scope} resolved to a mark"
        );
        let mut live = parsed.clone();
        let retained = CitationMark {
            block: block.clone(),
            rendered: rendered.clone(),
            range: from..to,
        };
        assert!(
            !mark_document(&mut live, &retained),
            "retained mark painted in {scope}"
        );
        assert_eq!(live, parsed);
    }
}

#[test]
fn citation_declines_repeated_letters_after_a_rule() {
    assert_mounted_citation_declined("rule", "aa", "a", &[7, 8]);
}

#[test]
fn citation_declines_repeated_words_after_four_rules() {
    assert_mounted_citation_declined("rules", "foo foo", "foo", &[8, 12]);
}

#[test]
fn citation_declines_identical_file_chips_after_inline_math() {
    assert_mounted_citation_declined("inline-math", "barbaz.rs", "barbaz.rs", &[24, 34]);
}

#[test]
fn citation_declines_repeated_prose_after_display_math() {
    assert_mounted_citation_declined("display-math", "hello hello", "hello", &[8, 14]);
}

#[test]
fn citation_declines_a_disclosure_body() {
    assert_mounted_citation_declined("details", "Hidden body", "Hidden body", &[10]);
}

#[test]
fn citation_declines_prose_in_a_cell_with_an_external_link() {
    assert_mounted_citation_declined("external", "Visit", "Visit", &[0]);
}

#[test]
fn citation_declines_prose_in_a_cell_with_a_descriptive_file_link() {
    assert_mounted_citation_declined("descriptive-file", "See", "See", &[0]);
}

#[test]
fn citation_declines_prose_when_a_nested_table_contains_an_external_link() {
    assert_mounted_citation_declined("nested-table", "See", "See", &[0]);
}

#[test]
fn citation_declines_thread_autolinks_and_url_labels() {
    for case in ["thread-auto", "thread-url-label", "thread-web-auto"] {
        assert_mounted_citation_declined(case, "ab.rs", "ab.rs", &[19, 25]);
    }
}

#[test]
fn citation_declines_footnote_references() {
    assert_mounted_citation_declined("footnote-one", "aaa", "a", &[6, 7, 8]);
    assert_mounted_citation_declined("footnote-two", "foo foo", "foo", &[7, 11]);
}

#[test]
fn citation_declines_markdown_and_html_images() {
    for case in ["image-empty-alt", "image-alt", "image-html"] {
        assert_mounted_citation_declined(case, "aa", "a", &[7, 8]);
    }
    assert_mounted_citation_declined("image-four", "foo foo", "foo", &[8, 12]);
}

#[test]
fn citation_declines_inline_image_unavailable_text() {
    assert_mounted_citation_declined(
        "image-fallback",
        "seventeen_char.rs",
        "seventeen_char.rs",
        &[32, 50],
    );
}

#[test]
fn citation_declines_empty_quotes_and_alerts() {
    assert_mounted_citation_declined("quote-empty", "aa", "a", &[7, 8]);
    assert_mounted_citation_declined("quote-four", "foo foo", "foo", &[8, 12]);
    assert_mounted_citation_declined("alert-empty", "aa", "a", &[9, 10]);
}

#[test]
fn citation_declines_empty_list_items() {
    assert_mounted_citation_declined("item-empty", "aa", "a", &[2, 3]);
}

#[test]
fn citation_declines_nested_tables_with_file_chips() {
    assert_mounted_citation_declined("table-chip", "aa", "a", &[10, 11]);
    assert_mounted_citation_declined("table-four", "foo foo", "foo", &[28, 32]);
}

#[test]
fn citation_declines_unsupported_link_destinations_inside_headings_and_lists() {
    assert_mounted_citation_declined("heading-unsafe", "aa", "aa", &[0]);
    assert_mounted_citation_declined("list-unsafe", "aa", "aa", &[0]);
}

#[test]
fn citation_declines_unsupported_content_in_an_allowed_link() {
    assert_mounted_citation_declined("link-child-unsafe", "aa", "aa", &[0]);
}

#[test]
fn citation_declines_html_thematic_breaks() {
    assert_mounted_citation_declined("html-rule", "aa", "a", &[7, 8]);
}

fn citation_mouse_contact(app: &Headless, selector: &str, phase: nsh_core::TouchPhase) {
    let target = app.screen().id(selector).unwrap();
    let nodes = app.screen().layout_nodes();
    let page = nodes
        .iter()
        .find(|node| node.id == target)
        .unwrap()
        .bounds
        .center();
    let mut path = Vec::new();
    let mut id = target;
    while let Some(node) = nodes.iter().find(|node| node.id == id) {
        path.push(id);
        if node.parent == id {
            break;
        }
        id = node.parent;
    }
    app.engine().control().dispatch_event(
        nsh_core::ROOT_ID,
        EventKind::Touch,
        EventPayload::Touch(Box::new(nsh_core::TouchEvent {
            phase,
            timestamp: 0.0,
            activated: None,
            points: vec![nsh_core::TouchPoint {
                id: 0,
                target,
                path: path.clone(),
                page,
                location: Point::default(),
                changed: true,
                pointer_type: nsh_core::PointerType::Mouse,
            }],
        })),
    );
}

#[test]
fn citation_click_into_composer_commits_before_typing() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Keep this comment").unwrap();
    // The headless press helper requires a Press handler, but the native
    // editor handles pointer input itself. Send the surface's touch path.
    for phase in [nsh_core::TouchPhase::Start, nsh_core::TouchPhase::End] {
        citation_mouse_contact(&app, COMPOSER_INPUT, phase);
    }
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.type_text(COMPOSER_INPUT, "Please fix").unwrap();
    app.wait_until(
        "prompt text and committed comment",
        nsh_testing::WAIT,
        |screen| {
            screen.shows("Draft quote assistant-message 10 24 selected words Keep this comment")
                && screen
                    .span_style("id:composer-editor >> text:Please fix")
                    .is_ok()
        },
    )
    .unwrap();
}

#[test]
fn citation_comment_survives_pending_question_and_stays_in_the_thread_draft() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Keep with the normal draft")
        .unwrap();
    app.press_key("f4").unwrap();
    app.wait_for("Draft quote assistant-message 10 24 selected words Keep with the normal draft")
        .unwrap();
    app.wait_for("Active prompt: answer seed").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
}

#[test]
fn citation_comment_survives_composer_remount() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Keep across layouts").unwrap();
    app.press_key("f7").unwrap();
    app.wait_for_gone(COMPOSER_INPUT, nsh_testing::WAIT)
        .unwrap();
    app.press_key("f7").unwrap();
    app.wait_for("role:button[View cited assistant text: Keep across layouts]")
        .unwrap();
    app.press("id:citation-comment-trigger").unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    assert_eq!(
        app.screen().input_text(COMMENT_INPUT).unwrap(),
        Some("Keep across layouts")
    );
}

#[test]
fn citation_first_pencil_mouse_click_closes_the_inserted_comment() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    let pencil = "id:citation-comment-trigger";
    app.wait_for(pencil).unwrap();
    citation_mouse_contact(&app, pencil, nsh_core::TouchPhase::Start);
    app.next_frame(nsh_testing::WAIT).unwrap();
    assert!(
        app.screen().matches(COMMENT_INPUT).unwrap(),
        "pencil pointer-down must stay inside the overlay"
    );
    citation_mouse_contact(&app, pencil, nsh_core::TouchPhase::End);
    app.press(pencil).unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press(pencil).unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
}

const FIRST_PENCIL: &str = "id:citation-comment-trigger >> nth=0";
const SECOND_PENCIL: &str = "id:citation-comment-trigger >> nth=1";

fn citation_press_pencil(app: &mut Headless, selector: &str) {
    // Keyboard activation sends Press without the outside pointer event.
    let node = app.screen().press_target(selector).unwrap().unwrap();
    app.engine()
        .control()
        .dispatch_event(node, EventKind::Press, EventPayload::None);
    assert!(app.settle());
}

fn citation_open_first_of_two_comments() -> Headless {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "First note").unwrap();
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    citation_selection(&mut app, Some(25), "after");
    app.wait_for("id:assistant-selection-cite").unwrap();
    app.press("id:assistant-selection-cite").unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    app.type_text(COMMENT_INPUT, "Second note").unwrap();
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.wait_for(SECOND_PENCIL).unwrap();
    citation_press_pencil(&mut app, FIRST_PENCIL);
    app.wait_for(COMMENT_INPUT).unwrap();
    assert_eq!(
        app.screen().input_text(COMMENT_INPUT).unwrap(),
        Some("First note")
    );
    app
}

#[test]
fn citation_other_pencil_layout_does_not_reanchor_open_comment() {
    let mut app = citation_open_first_of_two_comments();
    let node = app.screen().id(SECOND_PENCIL).unwrap();
    let nodes = app.screen().layout_nodes();
    let parent = nodes.iter().find(|view| view.id == node).unwrap().parent;
    let bounds = nodes.iter().find(|view| view.id == parent).unwrap().bounds;
    app.engine()
        .control()
        .dispatch_event(parent, EventKind::Layout, EventPayload::Layout(bounds));
    assert!(app.settle());

    citation_mouse_contact(&app, FIRST_PENCIL, nsh_core::TouchPhase::Start);
    assert!(app.settle());
    assert_eq!(
        app.screen().input_text(COMMENT_INPUT).unwrap(),
        Some("First note")
    );
    citation_mouse_contact(&app, FIRST_PENCIL, nsh_core::TouchPhase::End);
    assert!(app.settle());
}

#[test]
fn citation_other_pencil_switches_open_comment() {
    let mut app = citation_open_first_of_two_comments();
    citation_press_pencil(&mut app, SECOND_PENCIL);
    app.wait_for(COMMENT_INPUT).unwrap();
    assert_eq!(
        app.screen().input_text(COMMENT_INPUT).unwrap(),
        Some("Second note")
    );
}

#[test]
fn citation_pencil_press_dismisses_an_unchanged_open_editor() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Existing note").unwrap();
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press("id:citation-comment-trigger").unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    app.press("id:citation-comment-trigger").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.wait_for("Draft quote assistant-message 10 24 selected words Existing note")
        .unwrap();
}

#[test]
fn citation_jump_retries_after_history_error() {
    let mut app = start_citation_fixture();
    let chip = "role:button[Go to quoted response: Prior assistant text]";
    app.press_key("f6").unwrap();
    app.press(chip).unwrap();
    app.wait_for("Could not load the cited response").unwrap();
    app.press_key("f5").unwrap();
    app.press(chip).unwrap();
    let older = "id:assistant-citation-source >> text:Prior assistant text";
    app.wait_for(older).unwrap();
    assert!(app.screen().span_style(older).unwrap().background.is_some());
}

#[test]
fn citation_paged_user_role_is_checked_before_the_timeline_memo_updates() {
    let mut app = start_citation_fixture();
    app.press("id:check-cited-user-page").unwrap();
    app.wait_for("The citation does not refer to an assistant response")
        .unwrap();
    app.wait_for("Prior user text").unwrap();
}

#[test]
fn citation_reply_card_keeps_a_partially_highlighted_file_link_active() {
    let mut app = start_citation_fixture();
    app.press_key("alt+k").unwrap();
    let file = "role:button[File options for main.rs]";
    app.wait_for(file).unwrap();
    let reply = "id:sent-response-reply >> role:button[Go to the response this replies to: main]";
    app.wait_for("Reviewed by Geometry").unwrap();
    app.press(reply).unwrap();
    app.wait_until("a marked file label", nsh_testing::WAIT, |screen| {
        screen
            .span_style("id:cited-file-label")
            .is_ok_and(|style| style.background.is_some())
    })
    .unwrap();
    assert!(app.screen().matches(file).unwrap());
    app.press(file).unwrap();
    app.wait_for("Copy full path").unwrap();
}

#[test]
fn citation_tab_does_not_focus_a_background_thread_toolbar() {
    let mut app = start_citation_fixture();
    citation_selection(&mut app, Some(10), "selected words");
    app.wait_for("id:assistant-selection-cite").unwrap();
    app.press_key("f3").unwrap();
    app.wait_for("Changed thread").unwrap();
    // Keep the foreground input focused so native tab traversal skips the background toolbar.
    app.press_key("tab").unwrap();
    app.press_key("enter").unwrap();
    assert!(!app.screen().matches(COMMENT_INPUT).unwrap());
}

#[test]
fn citation_tab_does_not_steal_focus_from_the_command_palette() {
    let mut app = start_citation_fixture();
    citation_selection(&mut app, Some(10), "selected words");
    app.wait_for("id:assistant-selection-cite").unwrap();
    app.press_key("f2").unwrap();
    app.wait_for("role:combobox[Command palette]").unwrap();
    app.press_key("tab").unwrap();
    app.press_key("enter").unwrap();
    assert!(!app.screen().matches(COMMENT_INPUT).unwrap());
}

#[test]
fn citation_jump_reaches_a_destination_already_on_the_compact_stack() {
    let mut app = start_citation_fixture();
    let destination = "id:assistant-citation-source >> text:selected words";
    let source = app.screen().id("id:assistant-citation-source").unwrap();
    app.press_key("f3").unwrap();
    app.wait_for("Changed thread").unwrap();
    app.press_key("f10").unwrap();
    app.wait_for("Original thread").unwrap();
    let screen = app.screen();
    assert_eq!(
        screen.id("id:assistant-citation-source").unwrap(),
        source,
        "destination stayed mounted"
    );
    assert!(screen.span_style(destination).unwrap().background.is_some());
}

#[test]
fn citation_save_checks_the_rewritten_prompt_before_the_draft_effect_runs() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Must not attach to the rewritten draft")
        .unwrap();
    app.press_key("alt+s").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.wait_until("rewritten prompt", nsh_testing::WAIT, |screen| {
        screen
            .span_style("id:composer-editor >> text:replacement draft")
            .is_ok()
    })
    .unwrap();
    app.press("id:citation-comment-trigger").unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    assert_eq!(app.screen().input_text(COMMENT_INPUT).unwrap(), Some(""));
}

#[test]
fn citation_insert_rejects_a_foreign_thread() {
    let mut app = start_citation_fixture();
    app.press_key("ctrl+f10").unwrap();
    app.wait_for("Probe citation refused").unwrap();
    assert!(app.screen().shows("No citation in draft"));
}

#[test]
fn citation_insert_rejects_a_disabled_composer() {
    let mut app = start_citation_fixture();
    app.press_key("f4").unwrap();
    app.wait_for("Active prompt: answer seed").unwrap();
    app.press_key("ctrl+f11").unwrap();
    app.wait_for("Probe citation refused").unwrap();
    assert!(app.screen().shows("No citation in draft"));
}

fn long_citation_selection() -> String {
    let limit = t3_contracts::assistant_citations::ASSISTANT_CITATION_MAX_TEXT_LENGTH;
    let chars = limit / 2;
    format!(
        "{}{}",
        "🦀".repeat(chars),
        "x".repeat(limit - 2 * chars + 1)
    )
}

#[test]
fn citation_selection_over_the_utf16_limit_has_a_disabled_action() {
    let mut app = start_citation_fixture();
    app.press_key("alt+l").unwrap();
    citation_selection(&mut app, Some(0), &long_citation_selection());
    app.wait_for("Shorten selection").unwrap();
    assert!(
        app.screen()
            .matches("role:button[Selection is too long to cite]")
            .unwrap()
    );
    let _ = app.press("id:assistant-selection-cite");
    assert!(!app.screen().matches(COMMENT_INPUT).unwrap());
}

#[test]
fn citation_overlength_selection_does_not_intercept_tab() {
    let mut app = start_citation_fixture();
    app.press_key("alt+l").unwrap();
    citation_selection(&mut app, Some(0), &long_citation_selection());
    app.wait_for("Shorten selection").unwrap();
    app.press_key("alt+j").unwrap();
    app.press_key("tab").unwrap();
    app.press_key("enter").unwrap();
    app.wait_for("Next tab stop activated").unwrap();
}

#[test]
fn citation_pencil_shift_tab_moves_to_the_source_action() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press_key("alt+p").unwrap();
    app.press_key("shift+tab").unwrap();
    app.press_key("enter").unwrap();
    app.wait_until("cited text is highlighted", nsh_testing::WAIT, |screen| {
        screen
            .span_style("id:assistant-citation-source >> text:selected words")
            .is_ok_and(|style| style.background.is_some())
    })
    .unwrap();
}

#[test]
fn citation_question_takeover_preserves_a_replacement_in_the_original_draft() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Stale note").unwrap();
    app.press_key("alt+q").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.wait_for("Normal draft tail retained").unwrap();
    app.wait_for("Draft quote assistant-message 10 24 selected words")
        .unwrap();
    app.wait_for("Active prompt: answer seed").unwrap();
}

#[test]
fn citation_save_racing_a_question_draft_commits_to_the_opened_key() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.type_text(COMMENT_INPUT, "Note before takeover")
        .unwrap();
    app.press_key("alt+shift+q").unwrap();
    app.wait_for("Draft quote assistant-message 10 24 selected words Note before takeover")
        .unwrap();
    app.wait_for("Active prompt: answer seed").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
}

#[test]
fn citation_pencil_tab_moves_the_caret_after_the_atom() {
    let mut app = start_citation_fixture();
    open_selected_comment(&mut app);
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press_key("f9").unwrap();
    app.wait_until("rewritten prompt", nsh_testing::WAIT, |screen| {
        screen
            .span_style("id:composer-editor >> text:replacement draft")
            .is_ok()
    })
    .unwrap();
    app.press_key("alt+p").unwrap();
    app.press_key("tab").unwrap();
    app.press_key("z").unwrap();
    app.wait_until(
        "new text directly after the citation",
        nsh_testing::WAIT,
        |screen| {
            screen
                .span_style("id:composer-editor >> text:z  replacement draft")
                .is_ok()
        },
    )
    .unwrap();
}

#[component]
fn CitationSendFixture() -> impl IntoElement {
    use crate::screens::{
        composer::{
            drafts::ComposerDrafts,
            editor::{
                ComposerEditor, ComposerPromptEditorProps, EditorMode,
                composer_prompt_editor_tiptap,
            },
        },
        thread::citation_editor::{EditCitation, composer_citation_editor},
    };
    use t3_client::thread_views::composer::citations;

    crate::theme::install(&Default::default());
    let tasks = crate::runtime::tasks::TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    let key = ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    };
    let service = client.composer_drafts();
    let drafts = ComposerDrafts::attach(
        crate::runtime::services::composer::composer_drafts(&client),
        key.clone(),
    );
    cleanup(move || drop(client));
    let editor = ComposerEditor::new("", 0, EditorMode::Rich, Default::default()).unwrap();
    drafts.bind_editor(editor.clone());
    let citations = ThreadCitations::new(key.clone());
    provide_context(citations.clone());
    let accept = signal(false);
    let allowed = signal(true);
    let sent_comment = signal(String::new());
    let changes = signal(Vec::<String>::new());
    let anchor = element_ref();
    let submit = {
        let editor = editor.clone();
        let service = service.clone();
        let key = key.clone();
        Rc::new(
            move |snapshot: crate::screens::composer::editor::ComposerSnapshot, _| {
                let quote = citations::collect(&snapshot.value).pop().unwrap();
                sent_comment.set(quote.citation.comment.flatten().unwrap());
                if accept.get_untracked() {
                    service.set_prompt(&key, String::new(), 0).unwrap();
                    editor.reset_after_send().unwrap();
                    true
                } else {
                    false
                }
            },
        )
    };
    let comment = composer_citation_editor(
        service,
        key,
        drafts,
        editor.clone(),
        computed(move || allowed.get()),
        submit,
        anchor,
    );
    let edit = use_context::<EditCitation>().expect("citation editor actions");
    let comment_probe = edit.comment.clone();
    let toggle_ref = element_ref();
    let toggle = {
        let editor = editor.clone();
        move |index: usize| {
            let map = editor.read_map();
            let cite = citations::collect(&map.value)
                .into_iter()
                .nth(index)
                .unwrap();
            let run = map
                .runs
                .iter()
                .find(|run| {
                    run.md_start == cite.range.start
                        && run.node_name.as_deref() == Some("composer-citation")
                })
                .unwrap();
            (edit.toggle)(run.pm_pos, &cite.source, toggle_ref);
        }
    };
    let utterance = composer_prompt_editor_tiptap(
        editor,
        ComposerPromptEditorProps::default(),
        move |snapshot| {
            // Record native emissions without rewriting this fixture's controlled draft.
            changes.update(|changes| changes.push(snapshot.value));
        },
        |_| {},
    );
    let insert = citations.insert;
    let citation: t3_contracts::assistant_citations::AssistantCitation =
        serde_json::from_value(sample(r#"{"version":1,"environmentId":"env","threadId":"thread","messageId":"assistant-message","text":"selected words","start":0,"end":14,"prefix":"","suffix":""}"#)).unwrap();
    let second = t3_contracts::assistant_citations::AssistantCitation {
        text: "Second quote".into(),
        ..citation.clone()
    };
    let switch = toggle.clone();
    let switched = signal(None::<String>);
    view()
        .w_full()
        .h_full()
        .child(view().h(px(150.0)))
        .child(
            nsh_base::button()
                .test_id("insert-citation")
                .on_press(move || {
                    assert!(insert.get().expect("mounted")(&citation));
                })
                .child(text(t("Insert citation"))),
        )
        .child(
            nsh_base::button()
                .test_id("accept-send")
                .on_press(move || accept.set(true))
                .child(text(t("Accept send"))),
        )
        .child(
            view()
                .flex_row()
                .child(
                    nsh_base::button()
                        .test_id("insert-second-citation")
                        .on_press(move || {
                            assert!(insert.get().expect("mounted")(&second));
                        })
                        .child(text(t("Insert second citation"))),
                )
                .child(
                    nsh_base::button()
                        .test_id("try-disabled-pencil")
                        .on_press(move || {
                            allowed.set(false);
                            toggle(0);
                        })
                        .child(text(t("Toggle disabled pencil"))),
                )
                .child(nsh_base::button().test_id("switch-oversized-comment").element_ref(&toggle_ref)
                    .on_press(move || {
                        switch(0);
                        let comment = "n".repeat(t3_contracts::assistant_citations::ASSISTANT_CITATION_MAX_COMMENT_LENGTH + 1);
                        comment_probe(Some(comment)).expect("first comment opened");
                        switch(1);
                        switched.set(comment_probe(None));
                    })
                    .child(text(t("Switch citation comment")))),
        )
        .child(text(move || format!("Open quote: {}", switched.get().unwrap_or_default())))
        .child(view().element_ref(&anchor).child(utterance).child(comment))
        .child(text(move || {
            format!("Submitted comment: {}", sent_comment.get())
        }))
        .child(text(move || {
            if drafts.view.get().writable {
                "Draft is writable"
            } else {
                ""
            }
        }))
        .child(text(move || {
            format!("Prompt changes: {}", changes.get().join(" "))
        }))
}

fn start_citation_send_fixture() -> Headless {
    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1000.0), px(720.0)),
        ..EngineConfig::new(Root::of::<CitationSendFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    let mut app = Headless::start(config).unwrap();
    app.wait_for("Draft is writable").unwrap();
    app
}

#[test]
fn citation_save_and_send_leaves_a_cleared_composer_unfocused() {
    let mut app = start_citation_send_fixture();
    app.press("id:accept-send").unwrap();
    app.press("id:insert-citation").unwrap();
    app.type_text(COMMENT_INPUT, "Accepted note").unwrap();
    app.press_key("ctrl+enter").unwrap();
    app.wait_for("Submitted comment: Accepted note").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press_key("z").unwrap();
    assert!(
        !app.screen()
            .matches("id:composer-editor >> text:z")
            .unwrap()
    );
    assert!(!app.screen().shows("Prompt changes: z"));
}

#[test]
fn citation_save_and_send_restores_the_caret_if_submit_declines() {
    let mut app = start_citation_send_fixture();
    app.press("id:insert-citation").unwrap();
    app.type_text(COMMENT_INPUT, "Declined note").unwrap();
    app.press_key("ctrl+enter").unwrap();
    app.wait_for("Submitted comment: Declined note").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
    app.press_key("z").unwrap();
    app.wait_for("id:composer-editor >> text:z").unwrap();
}

fn insert_without_comment(app: &mut Headless, button: &str) {
    app.press(button).unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    app.press_key("enter").unwrap();
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
}

#[test]
fn citation_fallback_anchor_treats_the_composer_as_outside() {
    let mut app = start_citation_send_fixture();
    app.press("id:insert-citation").unwrap();
    app.wait_for(COMMENT_INPUT).unwrap();
    for phase in [nsh_core::TouchPhase::Start, nsh_core::TouchPhase::End] {
        citation_mouse_contact(&app, COMPOSER_INPUT, phase);
    }
    app.wait_for_gone(COMMENT_INPUT, nsh_testing::WAIT).unwrap();
}

#[test]
fn citation_disabled_pencil_cannot_open_an_existing_comment() {
    let mut app = start_citation_send_fixture();
    insert_without_comment(&mut app, "id:insert-citation");
    app.press("id:try-disabled-pencil").unwrap();
    app.next_frame(nsh_testing::WAIT).unwrap();
    assert!(!app.screen().matches(COMMENT_INPUT).unwrap());
}

#[test]
fn citation_oversized_comment_blocks_switching_to_another_pencil() {
    let mut app = start_citation_send_fixture();
    insert_without_comment(&mut app, "id:insert-citation");
    insert_without_comment(&mut app, "id:insert-second-citation");
    app.press("id:switch-oversized-comment").unwrap();
    app.wait_for("Open quote: selected words").unwrap();
}

#[path = "citation_allowlist_tests.rs"]
mod citation_allowlist;
