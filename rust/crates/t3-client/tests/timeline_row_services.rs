//! The worktree-setup card and signed asset URL services the timeline rows bind to
//! (useWorktreeSetup.ts, assetUrls.ts), against the fake server.
#![allow(clippy::unwrap_used)]

mod support {
    pub mod fake_server;
}
use futures::{FutureExt, StreamExt, channel::mpsc};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use support::fake_server::*;
use t3_client::{
    ClientError, ClientStore, composition::ClientRuntime, connection::PairingInput,
    permissions::SessionGrants, services::assets::AssetUrlState, types::ThreadKey,
};
use t3_contracts::{
    assets::AssetResource,
    orchestration_v2::OrchestrationV2CreationSource,
    rpc::{RpcMethod, WsOrchestrationV2SubscribeShellRpc},
    worktree_setup::WorktreeSetupSnapshot,
};
use t3_rpc::{Exit, HandlerOutput};

type Frames = Rc<RefCell<Vec<mpsc::UnboundedSender<Value>>>>;

struct Server {
    calls: Rc<RefCell<Vec<(String, Value)>>>,
    setup_streams: Frames,
    cancel: Rc<RefCell<Result<Value, Value>>>,
}

fn key(thread: &str) -> ThreadKey {
    ThreadKey {
        environment: environment("env"),
        thread: support::fake_server::thread(thread),
    }
}

/// `t1` has a worktree and a preparing run; `t2` has neither.
fn shell() -> Value {
    let mut shell = shell_snapshot(&["t1", "t2"]);
    let t1 = &mut shell["threads"][0];
    t1["worktreePath"] = json!("/repo/.t3/worktrees/feature");
    t1["latestRunId"] = json!("run-1");
    t1["status"] = json!("preparing");
    shell
}

fn setup(h: &mut Harness) -> (ClientRuntime<TestPlatform>, Server) {
    let server = Server {
        calls: Rc::default(),
        setup_streams: Rc::default(),
        cancel: Rc::new(RefCell::new(Ok(json!({"cancelled":true})))),
    };
    h.server().state.borrow_mut().extra_methods = vec![
        ("subscribeWorktreeSetup", t3_rpc::CallKind::Stream),
        ("worktreeSetup.cancel", t3_rpc::CallKind::Unary),
        ("assets.createUrl", t3_rpc::CallKind::Unary),
    ];
    let (calls, streams, cancel) = (
        server.calls.clone(),
        server.setup_streams.clone(),
        server.cancel.clone(),
    );
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        let tag = request.tag.as_str();
        if tag == WsOrchestrationV2SubscribeShellRpc::TAG {
            return Some(HandlerOutput::Stream(
                futures::stream::once(async {
                    Ok(vec![
                        json!({"kind":"snapshot","snapshot":shell()}),
                        json!({"kind":"synchronized"}),
                    ])
                })
                .chain(futures::stream::pending())
                .boxed_local(),
            ));
        }
        calls
            .borrow_mut()
            .push((tag.to_owned(), request.payload.clone()));
        match tag {
            "subscribeWorktreeSetup" => {
                let (sender, receiver) = mpsc::unbounded();
                streams.borrow_mut().push(sender);
                Some(HandlerOutput::Stream(
                    receiver.map(|value| Ok(vec![value])).boxed_local(),
                ))
            }
            "worktreeSetup.cancel" => {
                let answer = cancel.borrow().clone();
                Some(HandlerOutput::Unary(
                    async move {
                        match answer {
                            Ok(value) => Exit::success(value),
                            Err(error) => Exit::fail(error),
                        }
                    }
                    .boxed_local(),
                ))
            }
            "assets.createUrl" => Some(HandlerOutput::Unary(
                async {
                    Exit::success(json!({"relativeUrl":"/api/assets/signed?token=abc","expiresAt":4102444800000_i64,
                        "imageDimensions":{"width":64,"height":32}}))
                }
                .boxed_local(),
            )),
            _ => None,
        }
    }));
    let runtime = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(runtime.pair(PairingInput {
        pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
        ..Default::default()
    }))
    .unwrap();
    h.settle();
    (runtime, server)
}

fn grant(runtime: &ClientRuntime<TestPlatform>, scopes: &[&str]) {
    runtime
        .client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(SessionGrants {
            valid: true,
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
        });
}

fn snapshot(phase: &str, sequence: u64) -> Value {
    json!({"threadId":"t1","phase":phase,"startedAt":"2026-10-26T12:00:00.000Z","endedAt":null,
        "branch":"t3/feature","baseRef":"main","worktreePath":"/repo/.t3/worktrees/feature","setupScript":null,
        "stages":[{"id":"fetch","status":if phase == "running" {"running"} else {"done"},"startedAt":"2026-10-26T12:00:00.000Z",
            "endedAt":null,"percent":null,"detail":null,"tail":[]}],
        "error":null,"sequence":sequence})
}

fn subscribes(server: &Server, tag: &str) -> usize {
    server
        .calls
        .borrow()
        .iter()
        .filter(|(t, _)| t == tag)
        .count()
}

fn update_setup_shell(runtime: &ClientRuntime<TestPlatform>, fields: Value) {
    let key = key("t1");
    let mut wire = shell()["threads"][0].clone();
    wire.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    let generation = runtime.store().snapshot().environments[&key.environment].session;
    runtime
        .store()
        .update_shell(&key.environment, generation, |shell| {
            Rc::make_mut(shell.snapshot.as_mut().unwrap()).threads[0] =
                serde_json::from_value(wire).unwrap();
            true
        });
}

#[test]
fn setup_follows_only_threads_that_need_it_and_holds_the_newest_snapshot() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let mut idle = runtime.worktree_setup().watch(key("t2"));
    h.settle();
    let first = h.run(async move { (idle.next().await.unwrap(), idle) });
    let (view, idle) = first;
    assert_eq!(view.snapshot, None);
    assert!(!view.preparing);
    assert_eq!(subscribes(&server, "subscribeWorktreeSetup"), 0);
    drop(idle);

    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    let (view, mut watch) = h.run(async move { (watch.next().await.unwrap(), watch) });
    // The run is preparing, so the card is pending before any snapshot arrives.
    assert!(view.preparing);
    assert_eq!(view.snapshot, None);
    assert_eq!(subscribes(&server, "subscribeWorktreeSetup"), 1);
    assert_eq!(
        server
            .calls
            .borrow()
            .iter()
            .find(|(tag, _)| tag == "subscribeWorktreeSetup")
            .unwrap()
            .1,
        json!({"threadId":"t1"}),
        "the subscription names the thread"
    );

    let stream = server.setup_streams.borrow()[0].clone();
    let mut progress = snapshot("running", 2);
    progress["stages"][0]["id"] = json!("checkout");
    progress["stages"][0]["percent"] = json!(42);
    stream.unbounded_send(progress).unwrap();
    h.settle();
    let (view, mut watch) = h.run(async move { (watch.next().await.unwrap(), watch) });
    let shown = view.snapshot.clone().unwrap();
    assert_eq!(shown.sequence, 2);
    let row = view.row_input.as_ref().unwrap();
    assert_eq!(row["phase"], "running");
    assert_eq!(row["stages"][0]["percent"], 42);

    // Older and foreign snapshots keep the newest on screen.
    stream.unbounded_send(snapshot("running", 1)).unwrap();
    let mut wrong_thread = snapshot("failed", 99);
    wrong_thread["threadId"] = json!("t2");
    stream.unbounded_send(wrong_thread).unwrap();
    h.settle();
    assert!(watch.next().now_or_never().is_none(), "nothing changed");

    stream.unbounded_send(snapshot("failed", 3)).unwrap();
    h.settle();
    let (view, watch) = h.run(async move { (watch.next().await.unwrap(), watch) });
    assert_eq!(view.snapshot.unwrap().sequence, 3);
    drop(watch);
    h.settle();
    assert!(
        stream.is_closed(),
        "dropping the watch ends the server subscription"
    );
}

#[test]
fn reconnect_clears_progress_and_refuses_cancel_from_the_old_session() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let service = runtime.worktree_setup();
    let mut watch = service.watch(key("t1"));
    h.settle();
    assert!(watch.next().now_or_never().unwrap().unwrap().preparing);
    let old = server.setup_streams.borrow()[0].clone();
    old.unbounded_send(snapshot("running", 5)).unwrap();
    h.settle();
    let live = watch.next().now_or_never().unwrap().unwrap();
    assert_eq!(live.snapshot.as_ref().unwrap().sequence, 5);
    let scheduled_cancel = service.cancel(&key("t1"), &live);

    h.run(runtime.reconnect(&environment("env"))).unwrap();
    h.settle();
    assert!(
        old.is_closed(),
        "the replaced session stopped following setup"
    );
    assert!(old.unbounded_send(snapshot("failed", 99)).is_err());
    let current = server.setup_streams.borrow()[1].clone();
    current.unbounded_send(Value::Null).unwrap();
    h.settle();
    assert!(!h.run(service.cancel(&key("t1"), &live)).unwrap());
    assert!(!h.run(scheduled_cancel).unwrap());
    assert_eq!(subscribes(&server, "worktreeSetup.cancel"), 0);
    let cleared = watch
        .next()
        .now_or_never()
        .expect("clear old setup")
        .unwrap();
    assert!(cleared.snapshot.is_none());
    assert_eq!(subscribes(&server, "subscribeWorktreeSetup"), 2);

    current.unbounded_send(snapshot("running", 0)).unwrap();
    h.settle();
    let new = watch
        .next()
        .now_or_never()
        .expect("show replacement attempt")
        .unwrap();
    assert_eq!(new.snapshot.as_ref().unwrap().sequence, 0);
    assert!(h.run(service.cancel(&key("t1"), &new)).unwrap());
    let mut failed = snapshot("failed", 6);
    failed["error"] = json!("checkout failed");
    current.unbounded_send(failed).unwrap();
    h.settle();
    let view = watch.next().now_or_never().unwrap().unwrap();
    assert_eq!(view.snapshot.unwrap().sequence, 6);
    assert_eq!(view.row_input.unwrap()["error"], "checkout failed");
}

#[test]
fn cancel_refuses_a_superseded_attempt_in_the_same_session() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let service = runtime.worktree_setup();
    let mut watch = service.watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    stream.unbounded_send(snapshot("running", 5)).unwrap();
    h.settle();
    let original = watch.next().now_or_never().unwrap().unwrap();
    stream.unbounded_send(snapshot("failed", 6)).unwrap();
    let mut retry = snapshot("running", 0);
    retry["startedAt"] = json!("2026-10-26T12:05:00.000Z");
    stream.unbounded_send(retry).unwrap();
    h.settle();

    assert!(!h.run(service.cancel(&key("t1"), &original)).unwrap());
    assert_eq!(subscribes(&server, "worktreeSetup.cancel"), 0);
    let mut latest = watch.next().now_or_never().unwrap().unwrap();
    while let Some(Some(view)) = watch.next().now_or_never() {
        latest = view;
    }
    assert!(h.run(service.cancel(&key("t1"), &latest)).unwrap());
}

#[test]
fn setup_clears_when_the_tracker_is_empty_or_the_worktree_is_removed() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    stream.unbounded_send(snapshot("running", 5)).unwrap();
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    stream.unbounded_send(Value::Null).unwrap();
    h.settle();
    assert!(
        watch
            .next()
            .now_or_never()
            .expect("clear on null")
            .unwrap()
            .snapshot
            .is_none()
    );

    stream.unbounded_send(snapshot("running", 0)).unwrap();
    h.settle();
    assert!(
        watch
            .next()
            .now_or_never()
            .unwrap()
            .unwrap()
            .snapshot
            .is_some()
    );
    let key = key("t1");
    let generation = runtime.store().snapshot().environments[&key.environment].session;
    runtime
        .store()
        .update_shell(&key.environment, generation, |shell| {
            let thread = &mut Rc::make_mut(shell.snapshot.as_mut().unwrap()).threads[0];
            thread.worktree_path = None;
            thread.status =
                t3_contracts::orchestration_v2::OrchestrationV2ShellThreadStatus::Completed;
            true
        });
    h.settle();
    let view = watch
        .next()
        .now_or_never()
        .expect("clear on disable")
        .unwrap();
    assert!(view.snapshot.is_none());
    assert!(!view.preparing);
    assert!(stream.is_closed());
}

#[test]
fn retry_after_tracker_retention_accepts_the_new_attempts_reset_sequence() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    update_setup_shell(
        &runtime,
        json!({"status":"completed","latestRunStartedAt":NOW,
            "activityRunStatus":null,"activityRunStartedAt":null}),
    );
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    let mut failed_script = snapshot("done", 9);
    failed_script["stages"][0]["id"] = json!("setup-script");
    failed_script["stages"][0]["status"] = json!("failed");
    failed_script["stages"][0]["tail"] = json!(["Install failed"]);
    stream.unbounded_send(failed_script).unwrap();
    h.settle();
    let view = watch.next().now_or_never().unwrap().unwrap();
    assert_eq!(
        view.row_input.unwrap()["stages"][0]["tail"][0],
        "Install failed"
    );

    stream.unbounded_send(Value::Null).unwrap();
    h.settle();
    let after_eviction = watch.next().now_or_never();
    assert!(
        after_eviction.is_none(),
        "keep failed script after tracker eviction: {after_eviction:?}"
    );

    // A new tracker entry can reset sequence even if the clock did not advance.
    stream.unbounded_send(snapshot("running", 0)).unwrap();
    h.settle();
    let view = watch
        .next()
        .now_or_never()
        .expect("show the new attempt")
        .unwrap();
    assert_eq!(view.snapshot.unwrap().sequence, 0);
    assert_eq!(view.row_input.unwrap()["phase"], "running");
}

#[test]
fn a_queued_followup_does_not_need_a_projection_to_show_background_setup() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let key = key("t1");
    assert!(runtime.store().shared_thread(&key).is_none());
    let activity = |status| {
        json!({"status":"queued","latestRunId":"followup",
        "latestRunStartedAt":null,"activeRunId":"run-1",
        "activityRunStatus":status,"activityRunStartedAt":NOW})
    };
    update_setup_shell(&runtime, activity("preparing"));
    let mut watch = runtime.worktree_setup().watch(key);
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let mut progress = snapshot("running", 1);
    progress["stages"][0]["id"] = json!("agent");
    progress["stages"][0]["status"] = json!("done");
    server.setup_streams.borrow()[0]
        .unbounded_send(progress)
        .unwrap();
    h.settle();

    let preparing = watch.next().now_or_never().unwrap().unwrap();
    assert!(preparing.preparing);
    update_setup_shell(&runtime, activity("starting"));
    h.settle();
    let starting = watch.next().now_or_never().unwrap().unwrap();
    assert!(!starting.preparing);
    assert_eq!(
        (preparing.handed_off, starting.handed_off),
        (false, false),
        "neither phase has a run.startedAt timestamp"
    );

    update_setup_shell(&runtime, activity("running"));
    h.settle();
    let view = watch.next().now_or_never().unwrap().unwrap();
    assert!(view.handed_off);
    assert!(!view.preparing);
}

#[test]
fn done_setup_stays_visible_while_the_run_is_starting() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    update_setup_shell(
        &runtime,
        json!({"status":"starting","latestRunStartedAt":null,
            "activityRunStatus":"starting","activityRunStartedAt":NOW}),
    );
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    server.setup_streams.borrow()[0]
        .unbounded_send(snapshot("done", 1))
        .unwrap();
    h.settle();
    let view = watch
        .next()
        .now_or_never()
        .expect("show done while starting")
        .unwrap();
    assert_eq!(view.row_input.unwrap()["phase"], "done");
}

#[test]
fn done_setup_stays_retired_after_the_activity_run_completes() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    update_setup_shell(
        &runtime,
        json!({"status":"running","latestRunStartedAt":NOW,
            "activityRunStatus":"running","activityRunStartedAt":NOW}),
    );
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    assert!(
        watch
            .next()
            .now_or_never()
            .unwrap()
            .unwrap()
            .snapshot
            .is_none()
    );
    server.setup_streams.borrow()[0]
        .unbounded_send(snapshot("done", 1))
        .unwrap();
    h.settle();
    assert!(
        watch.next().now_or_never().is_none(),
        "a started turn hides done"
    );

    update_setup_shell(
        &runtime,
        json!({"status":"completed","latestRunStartedAt":NOW,
            "activityRunStatus":null,"activityRunStartedAt":null}),
    );
    h.settle();
    let after_completion = watch.next().now_or_never();
    assert!(
        after_completion.is_none(),
        "completion must not revive done: {after_completion:?}"
    );
}

#[test]
fn setup_failure_before_checkout_stays_until_an_optimistic_followup() {
    assert_setup_survives_without_a_worktree("failed");
}

#[test]
fn cancelled_setup_stays_until_an_optimistic_followup() {
    assert_setup_survives_without_a_worktree("cancelled");
}

fn assert_setup_survives_without_a_worktree(phase: &str) {
    let mut h = Harness::new("env");
    h.server().state.borrow_mut().hold_dispatches = true;
    let mut thread = thread_snapshot("t1");
    thread["projection"]["messages"] = json!([{
        "id":"first-message","threadId":"t1","runId":"run-1","nodeId":null,
        "role":"user","text":"First prompt","attachments":[],"streaming":false,
        "createdBy":"user","creationSource":"web","createdAt":NOW,"updatedAt":NOW
    }]);
    h.server()
        .state
        .borrow_mut()
        .thread_snapshots
        .insert("t1".into(), thread);
    let (runtime, server) = setup(&mut h);
    let mut preparing = json!({"status":"preparing","latestRunStartedAt":null,
        "activityRunStatus":"preparing","activityRunStartedAt":NOW});
    if phase == "failed" {
        preparing["worktreePath"] = Value::Null;
    }
    update_setup_shell(&runtime, preparing);
    runtime.open_thread(&key("t1"));
    h.settle();
    assert_eq!(
        runtime
            .store()
            .shared_thread(&key("t1"))
            .unwrap()
            .messages
            .len(),
        1
    );
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    let mut settled = snapshot(phase, 5);
    if phase == "failed" {
        settled["worktreePath"] = Value::Null;
        settled["error"] = json!("Fetch failed");
    }
    stream.unbounded_send(settled).unwrap();
    h.settle();
    let view = watch.next().now_or_never().unwrap().unwrap();
    assert_eq!(view.row_input.unwrap()["phase"], phase);

    update_setup_shell(
        &runtime,
        json!({"worktreePath":null,"status":phase,"latestRunStartedAt":null,
            "activityRunStatus":null,"activityRunStartedAt":null}),
    );
    h.settle();
    let view = watch
        .next()
        .now_or_never()
        .expect("preparing ends")
        .unwrap();
    assert!(!view.preparing);
    assert_eq!(
        view.row_input
            .as_ref()
            .and_then(|input| input["phase"].as_str()),
        Some(phase)
    );
    assert!(
        stream.is_closed(),
        "the settled card outlives the subscription"
    );

    h.run(runtime.send_message(&key("t1"), "Second prompt".into()))
        .unwrap();
    h.settle();
    assert_eq!(runtime.pending_messages(&key("t1")).len(), 1);
    assert_eq!(
        runtime
            .store()
            .shared_thread(&key("t1"))
            .unwrap()
            .messages
            .len(),
        1
    );
    let view = watch
        .next()
        .now_or_never()
        .expect("retire settled setup on send")
        .unwrap();
    assert!(view.snapshot.is_none());
}

// The server can commit the run's end to the shell before the tracker's terminal frame, or
// deliver both in one batch; either way the Failed/Cancelled card must survive.
#[test]
fn setup_failure_reported_by_the_shell_first_still_shows_the_tracker_failure() {
    assert_terminal_frame_survives_shell_end("failed", true);
}

#[test]
fn setup_cancel_reported_by_the_shell_first_still_shows_the_tracker_cancel() {
    assert_terminal_frame_survives_shell_end("cancelled", true);
}

#[test]
fn setup_failure_and_shell_end_in_one_batch_keep_the_failure() {
    assert_terminal_frame_survives_shell_end("failed", false);
}

#[test]
fn setup_cancel_and_shell_end_in_one_batch_keep_the_cancel() {
    assert_terminal_frame_survives_shell_end("cancelled", false);
}

fn assert_terminal_frame_survives_shell_end(phase: &str, shell_first: bool) {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let mut preparing = json!({"status":"preparing","latestRunStartedAt":null,
        "activityRunStatus":"preparing","activityRunStartedAt":NOW});
    preparing["worktreePath"] = Value::Null;
    update_setup_shell(&runtime, preparing);
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    stream.unbounded_send(snapshot("running", 4)).unwrap();
    h.settle();
    let running = watch.next().now_or_never().unwrap().unwrap();
    assert_eq!(running.row_input.unwrap()["phase"], "running");

    let mut settled = snapshot(phase, 5);
    settled["worktreePath"] = Value::Null;
    if phase == "failed" {
        settled["error"] = json!("Fetch failed");
    }
    let ended = json!({"worktreePath":null,"status":phase,"latestRunStartedAt":null,
        "activityRunStatus":null,"activityRunStartedAt":null});
    if shell_first {
        update_setup_shell(&runtime, ended);
        h.settle();
        let waiting = watch
            .next()
            .now_or_never()
            .flatten()
            .expect("Cancel disappears as soon as the shell ends preparation");
        assert_eq!(waiting.row_input.as_ref().unwrap()["phase"], "running");
        assert!(
            !waiting.can_cancel(),
            "the terminal wait offers no cancel action"
        );
        stream.unbounded_send(settled).unwrap();
    } else {
        stream.unbounded_send(settled).unwrap();
        update_setup_shell(&runtime, ended);
    }
    h.settle();
    let mut last = None;
    while let Some(Some(view)) = watch.next().now_or_never() {
        last = Some(view);
    }
    let view = last.expect("the setup view changes");
    assert!(!view.preparing);
    assert_eq!(
        view.row_input
            .as_ref()
            .and_then(|input| input["phase"].as_str()),
        Some(phase),
        "the terminal card must outlive the shell's end of preparation"
    );
    assert!(
        stream.is_closed(),
        "the subscription closes once the tracker has answered"
    );
}

/// A Running setup held after preparation ended without a worktree, with its tracker open.
fn waiting_setup(
    h: &mut Harness,
) -> (
    ClientRuntime<TestPlatform>,
    Server,
    futures::stream::LocalBoxStream<
        'static,
        t3_client::thread_views::worktree_setup::WorktreeSetupView,
    >,
    futures::channel::mpsc::UnboundedSender<Value>,
) {
    let (runtime, server) = setup(h);
    let mut preparing = json!({"status":"preparing","latestRunStartedAt":null,
        "activityRunStatus":"preparing","activityRunStartedAt":NOW});
    preparing["worktreePath"] = Value::Null;
    update_setup_shell(&runtime, preparing);
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    stream.unbounded_send(snapshot("running", 4)).unwrap();
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    update_setup_shell(
        &runtime,
        json!({"worktreePath":null,"status":"interrupted","latestRunStartedAt":null,
            "activityRunStatus":null,"activityRunStartedAt":null}),
    );
    h.settle();
    while let Some(Some(_)) = watch.next().now_or_never() {}
    assert!(
        !stream.is_closed(),
        "the tracker stays subscribed while it may still answer"
    );
    (runtime, server, watch, stream)
}

#[test]
fn removing_the_thread_while_waiting_for_the_tracker_closes_the_subscription() {
    let mut h = Harness::new("env");
    let (runtime, _server, mut watch, stream) = waiting_setup(&mut h);
    let key = key("t1");
    let generation = runtime.store().snapshot().environments[&key.environment].session;
    runtime
        .store()
        .update_shell(&key.environment, generation, |shell| {
            Rc::make_mut(shell.snapshot.as_mut().unwrap())
                .threads
                .clear();
            true
        });
    h.settle();
    let mut last = None;
    while let Some(Some(view)) = watch.next().now_or_never() {
        last = Some(view);
    }
    assert!(last.expect("the card clears").snapshot.is_none());
    assert!(
        stream.is_closed(),
        "a removed thread must not keep its tracker RPC"
    );
}

#[test]
fn a_tracker_that_ends_without_answering_releases_the_wait() {
    let mut h = Harness::new("env");
    let (runtime, server, mut watch, stream) = waiting_setup(&mut h);
    stream.close_channel();
    h.settle();
    let mut last = None;
    while let Some(Some(view)) = watch.next().now_or_never() {
        last = Some(view);
    }
    assert!(
        last.expect("the Running card clears").snapshot.is_none(),
        "a tracker that ended cannot finish the Running card"
    );
    update_setup_shell(
        &runtime,
        json!({"worktreePath":"/repo/.t3/worktrees/feature","status":"preparing",
            "latestRunStartedAt":null,"activityRunStatus":"preparing","activityRunStartedAt":NOW}),
    );
    h.settle();
    assert_eq!(
        server.setup_streams.borrow().len(),
        2,
        "a later worktree subscribes again"
    );
}

#[test]
fn a_tracker_that_ended_before_preparation_ends_does_not_start_a_wait() {
    for same_batch in [false, true] {
        let mut h = Harness::new("env");
        let (runtime, server) = setup(&mut h);
        let mut preparing = json!({"status":"preparing","latestRunStartedAt":null,
            "activityRunStatus":"preparing","activityRunStartedAt":NOW});
        preparing["worktreePath"] = Value::Null;
        update_setup_shell(&runtime, preparing);
        let mut watch = runtime.worktree_setup().watch(key("t1"));
        h.settle();
        watch.next().now_or_never().unwrap().unwrap();
        let stream = server.setup_streams.borrow()[0].clone();
        stream.unbounded_send(snapshot("running", 4)).unwrap();
        h.settle();
        watch.next().now_or_never().unwrap().unwrap();
        stream.close_channel();
        if !same_batch {
            h.settle();
        }
        update_setup_shell(
            &runtime,
            json!({"worktreePath":null,"status":"interrupted","latestRunStartedAt":null,
                "activityRunStatus":null,"activityRunStartedAt":null}),
        );
        h.settle();
        let mut last = None;
        while let Some(Some(view)) = watch.next().now_or_never() {
            last = Some(view);
        }
        assert!(
            last.expect("the Running card clears").snapshot.is_none(),
            "an ended tracker cannot finish the card (same batch: {same_batch})"
        );
        update_setup_shell(
            &runtime,
            json!({"worktreePath":"/repo/.t3/worktrees/feature","status":"preparing",
                "latestRunStartedAt":null,"activityRunStatus":"preparing",
                "activityRunStartedAt":NOW}),
        );
        h.settle();
        assert_eq!(
            server.setup_streams.borrow().len(),
            2,
            "a later worktree subscribes again (same batch: {same_batch})"
        );
    }
}

#[test]
fn an_old_sessions_tracker_end_does_not_stop_the_replacement_from_answering() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let mut preparing = json!({"status":"preparing","latestRunStartedAt":null,
        "activityRunStatus":"preparing","activityRunStartedAt":NOW});
    preparing["worktreePath"] = Value::Null;
    update_setup_shell(&runtime, preparing.clone());
    let mut watch = runtime.worktree_setup().watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let old = server.setup_streams.borrow()[0].clone();
    old.unbounded_send(snapshot("running", 4)).unwrap();
    h.settle();
    old.close_channel();
    h.settle();

    h.run(runtime.reconnect(&environment("env"))).unwrap();
    h.settle();
    update_setup_shell(&runtime, preparing);
    h.settle();
    let current = server.setup_streams.borrow().last().unwrap().clone();
    current.unbounded_send(snapshot("running", 0)).unwrap();
    h.settle();
    while let Some(Some(_)) = watch.next().now_or_never() {}

    update_setup_shell(
        &runtime,
        json!({"worktreePath":null,"status":"interrupted","latestRunStartedAt":null,
            "activityRunStatus":null,"activityRunStartedAt":null}),
    );
    h.settle();
    assert!(
        !current.is_closed(),
        "the replacement tracker may still answer"
    );
    let mut cancelled = snapshot("cancelled", 1);
    cancelled["worktreePath"] = Value::Null;
    current.unbounded_send(cancelled).unwrap();
    h.settle();
    let mut last = None;
    while let Some(Some(view)) = watch.next().now_or_never() {
        last = Some(view);
    }
    assert_eq!(
        last.and_then(|view| view.row_input)
            .and_then(|input| input["phase"].as_str().map(str::to_owned)),
        Some("cancelled".to_owned())
    );
}

#[test]
fn cancel_answers_the_server_result_keeps_failures_typed_and_skips_finished_setups() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    let service = runtime.worktree_setup();
    let mut watch = service.watch(key("t1"));
    h.settle();
    watch.next().now_or_never().unwrap().unwrap();
    let stream = server.setup_streams.borrow()[0].clone();
    stream.unbounded_send(snapshot("running", 1)).unwrap();
    h.settle();
    let running = watch.next().now_or_never().unwrap().unwrap();

    assert!(h.run(service.cancel(&key("t1"), &running)).unwrap());
    assert_eq!(
        server
            .calls
            .borrow()
            .iter()
            .find(|(tag, _)| tag == "worktreeSetup.cancel")
            .unwrap()
            .1,
        json!({"threadId":"t1"})
    );
    assert!(!h.run(service.cancel(&key("t2"), &running)).unwrap());
    assert_eq!(subscribes(&server, "worktreeSetup.cancel"), 1);

    *server.cancel.borrow_mut() = Ok(json!({"cancelled":false}));
    assert!(!h.run(service.cancel(&key("t1"), &running)).unwrap());

    // The method has no client-side scope guard; the server's refusal stays typed.
    *server.cancel.borrow_mut() = Err(json!({"_tag":"EnvironmentAuthorizationError",
        "message":"This session cannot change source control.","requiredScope":"source-control:write"}));
    let error = h.run(service.cancel(&key("t1"), &running)).unwrap_err();
    assert!(matches!(error, ClientError::Rejected { .. }), "{error:?}");
    assert!(
        error.to_string().contains("cannot change source control"),
        "{error}"
    );
    assert!(!h.run(service.cancel(&key_in("other"), &running)).unwrap());

    stream.unbounded_send(snapshot("done", 2)).unwrap();
    h.settle();
    let done = watch.next().now_or_never().unwrap().unwrap();
    assert!(!h.run(service.cancel(&key("t1"), &done)).unwrap());
    assert!(!h.run(service.cancel(&key("t1"), &running)).unwrap());
    assert_eq!(subscribes(&server, "worktreeSetup.cancel"), 3);
}

fn key_in(environment_id: &str) -> ThreadKey {
    ThreadKey {
        environment: environment(environment_id),
        thread: support::fake_server::thread("t1"),
    }
}

#[test]
fn setup_terminal_opens_only_for_the_shown_thread() {
    let mut h = Harness::new("env");
    let (runtime, _server) = setup(&mut h);
    let service = runtime.worktree_setup();
    let setup: WorktreeSetupSnapshot = serde_json::from_value(snapshot("running", 1)).unwrap();
    assert!(!service.open_terminal(&key("t2"), &setup, "setup-1"));
    assert!(!runtime.terminals().ui_state(&key("t2")).terminal_open);
    assert!(service.open_terminal(&key("t1"), &setup, "setup-1"));
    let state = runtime.terminals().ui_state(&key("t1"));
    assert!(state.terminal_open);
    assert_eq!(state.active_terminal_id, "setup-1");
}

fn workspace_image() -> AssetResource {
    serde_json::from_value(
        json!({"_tag":"workspace-file","threadId":"t1","path":"/repo/first.png"}),
    )
    .unwrap()
}

#[test]
fn asset_urls_mint_once_per_resource_and_resolve_against_the_connection() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    grant(&runtime, &["orchestration:read", "filesystem:read"]);
    let mut first = runtime
        .asset_urls()
        .watch(environment("env"), workspace_image());
    let mut second = runtime
        .asset_urls()
        .watch(environment("env"), workspace_image());
    h.settle();
    let (states, first, second) = h.run(async move {
        let mut states = vec![first.next().await.unwrap()];
        while !matches!(states.last(), Some(AssetUrlState::Success { .. })) {
            states.push(first.next().await.unwrap());
        }
        let mut other = second.next().await.unwrap();
        while !matches!(other, AssetUrlState::Success { .. }) {
            other = second.next().await.unwrap();
        }
        states.push(other);
        (states, first, second)
    });
    let AssetUrlState::Success { url, asset } = states.last().unwrap() else {
        unreachable!()
    };
    assert_eq!(url, &format!("{ORIGIN}/api/assets/signed?token=abc"));
    assert_eq!(
        asset.image_dimensions.clone().flatten().map(|d| d.width),
        Some(64)
    );
    assert_eq!(
        subscribes(&server, "assets.createUrl"),
        1,
        "readers share one mint"
    );
    drop((first, second));
}

#[test]
fn file_assets_without_file_access_never_mint() {
    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    grant(&runtime, &["orchestration:read"]);
    let mut watch = runtime
        .asset_urls()
        .watch(environment("env"), workspace_image());
    h.settle();
    let state = h.run(async move { watch.next().await.unwrap() });
    assert_eq!(
        state,
        AssetUrlState::Failure {
            missing_file_access: true
        }
    );
    assert_eq!(subscribes(&server, "assets.createUrl"), 0);
}

#[test]
fn bounded_file_reads_do_not_mint_without_filesystem_access() {
    use t3_client::workspace::project_files::assets::AssetReadError;

    let mut h = Harness::new("env");
    let (runtime, server) = setup(&mut h);
    grant(&runtime, &["orchestration:read"]);
    let read = runtime
        .project_files()
        .asset_bytes(&environment("env"), workspace_image(), 4, None);
    assert_eq!(h.run(read), Err(AssetReadError::Unavailable));
    assert_eq!(subscribes(&server, "assets.createUrl"), 0);
}
