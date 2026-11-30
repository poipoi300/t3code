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
