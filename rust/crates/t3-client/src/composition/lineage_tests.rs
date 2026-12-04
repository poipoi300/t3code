use super::*;
use crate::{
    ClientStore,
    composition::Spawner,
    testing::environment::{EnvironmentPlatform, FakeEnvironment, shell},
    types::EnvironmentId,
};
use futures::{channel::oneshot, executor::LocalPool, task::LocalSpawnExt};
use std::cell::RefCell;

const WRITE: &str = "orchestration.dispatchCommand";
fn key(thread: &str) -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("local".into()),
        thread: ThreadId(thread.into()),
    }
}

struct Fixture {
    pool: LocalPool,
    client: ClientRuntime<EnvironmentPlatform>,
    server: FakeEnvironment,
    parent: BoundThread,
}
impl Fixture {
    fn new() -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |f| spawner.spawn_local(f).expect("spawn"));
        let server = FakeEnvironment::new("local", spawn.clone());
        server.register(
            "orchestration.getThreadTitles",
            crate::testing::CallKind::Unary,
        );
        server.register("assets.createUrl", crate::testing::CallKind::Unary);
        server.register(
            "orchestration.stopWorkflow",
            crate::testing::CallKind::Unary,
        );
        server.edit_config(|cfg| cfg["environment"]["capabilities"]["sideChats"] = json!(true));
        let mut rows = shell(&[
            ("host", "Parent"),
            ("child", "Side chat"),
            ("fork", "Fork"),
            ("other", "Other"),
            ("foreign", "Other side chat"),
            ("agent", "Agent"),
        ]);
        for (index, parent, kind, side) in [
            (1, "host", "fork", true),
            (2, "host", "fork", false),
            (4, "other", "fork", true),
            (5, "host", "subagent", false),
        ] {
            rows["threads"][index]["lineage"] = json!({"parentThreadId":parent,"rootThreadId":parent,"relationshipToParent":kind,"sideChat":side});
        }
        server.set_shell(rows);
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(client.pair(server.pairing())).expect("pair");
        for id in ["host", "child"] {
            client.open_thread(&key(id));
        }
        pool.run_until_stalled();
        let parent = BoundThread::capture(&client, key("host")).expect("live session");
        Self {
            pool,
            client,
            server,
            parent,
        }
    }
    fn finish<T>(&mut self, result: oneshot::Receiver<T>) -> T {
        // The fixture has already delivered the reply or shell change. Virtual time is
        // stopped, so blocking on a pending result would hang instead of failing the test.
        self.pool.run_until_stalled();
        result
            .now_or_never()
            .expect("action did not settle")
            .expect("result")
    }

    fn edit_shell(&self, edit: impl FnOnce(&mut OrchestrationV2ShellSnapshot)) {
        self.client.store().update_shell(
            &self.parent.key.environment,
            self.parent.binding.generation(),
            |state| {
                edit(Rc::make_mut(state.snapshot.as_mut().expect("shell")));
                true
            },
        );
    }
}

#[test]
fn bound_actions_require_the_same_selected_thread_environment_and_generation() {
    let mut f = Fixture::new();
    let parent = &f.parent;
    let other_environment = ThreadKey {
        environment: EnvironmentId("remote".into()),
        thread: parent.key.thread.clone(),
    };
    for selected in [None, Some(key("other")), Some(other_environment)] {
        let result = f.pool.run_until(parent.delete_side_chat(
            &f.client,
            selected.as_ref(),
            &key("child").thread,
            false,
        ));
        assert!(matches!(result, Err(ClientError::SessionChanged)));
    }
    let session = parent.binding.generation();
    assert!(parent.accepts_frame(&f.client, session, SyncStatus::Live));
    assert!(!parent.accepts_frame(&f.client, Generation(session.0 + 1), SyncStatus::Live));
    for status in [
        SyncStatus::Cached,
        SyncStatus::Synchronizing,
        SyncStatus::Deleted,
    ] {
        assert!(!parent.accepts_frame(&f.client, session, status));
    }
    f.pool
        .run_until(f.client.reconnect(&parent.key.environment))
        .expect("replace session");
    f.pool.run_until_stalled();
    assert!(!parent.accepts_frame(&f.client, session, SyncStatus::Live));
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn a_side_chat_tab_only_accepts_its_own_child_and_live_projection() {
    let mut f = Fixture::new();
    for id in ["missing", "fork", "foreign"] {
        assert!(
            f.parent.side_chat(&f.client, &key(id).thread).is_none(),
            "{id}"
        );
        let result = f.pool.run_until(f.parent.delete_side_chat(
            &f.client,
            Some(&f.parent.key),
            &key(id).thread,
            false,
        ));
        assert!(matches!(result, Err(ClientError::SessionChanged)));
    }
    let child = key("child");
    f.client
        .store()
        .update_thread(&child, f.parent.binding.generation(), |state| {
            state.status = SyncStatus::Cached;
            true
        });
    let result = f.pool.run_until(f.parent.send_side_message(
        &f.client,
        Some(&f.parent.key),
        &child.thread,
        "question",
    ));
    assert!(matches!(result, Err(ClientError::SessionChanged)));
    f.client
        .store()
        .update_shell(&child.environment, f.parent.binding.generation(), |s| {
            s.status = SyncStatus::Synchronizing;
            true
        });
    assert!(f.parent.lineage(&f.client).rows.is_empty());
    assert!(f.parent.side_chat(&f.client, &child.thread).is_none());
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn an_unacknowledged_child_message_is_never_replayed_on_the_replacement_session() {
    let mut f = Fixture::new();
    let reply = f.server.defer_reply(WRITE);
    let client = f.client.clone();
    let parent = f.parent.clone();
    let (done, recv) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            let result = parent
                .send_side_message(
                    &client,
                    Some(&parent.key),
                    &key("child").thread,
                    "one question",
                )
                .await;
            done.send(result).expect("test listening");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(WRITE).len(), 1);
    f.server.disconnect_sockets();
    assert!(matches!(f.finish(recv), Err(ClientError::DeliveryUnknown)));
    drop(reply);
    f.pool
        .run_until(f.client.reconnect(&f.parent.key.environment))
        .expect("reconnect");
    f.pool.run_until_stalled();
    let calls = f.server.calls(WRITE);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["threadId"], "child");
    assert_eq!(calls[0]["text"], "one question");
}

#[test]
fn creating_a_side_chat_inherits_the_parent_and_sends_the_prompt_before_returning() {
    let mut f = Fixture::new();
    let done = Rc::new(RefCell::new(None));
    let result = done.clone();
    let parent = f.parent.clone();
    let client = f.client.clone();
    f.pool
        .spawner()
        .spawn_local(async move {
            *result.borrow_mut() = Some(
                parent
                    .start_side_chat(&client, || Some(parent.key.clone()), "side question")
                    .await,
            );
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    let fork = f.server.calls(WRITE);
    assert_eq!(fork.len(), 1);
    assert_eq!(fork[0]["type"], "thread.fork");
    assert_eq!(fork[0]["sourceThreadId"], "host");
    assert_eq!(fork[0]["sideChat"], true);
    assert_eq!(fork[0]["sourcePoint"], json!({"type":"latest_stable"}));
    let target = ThreadId(fork[0]["targetThreadId"].as_str().expect("id").to_string());
    assert!(done.borrow().is_none());
    f.edit_shell(|s| {
        let mut row = s.threads[1].clone();
        row.id = target.clone();
        s.threads.push(row);
    });
    f.pool.run_until_stalled();
    assert_eq!(
        done.borrow_mut()
            .take()
            .expect("finished")
            .expect("created"),
        target
    );
    let calls = f.server.calls(WRITE);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["type"], "message.dispatch");
    assert_eq!(calls[1]["threadId"], target.0);
    assert_eq!(calls[1]["text"], "side question");
    assert_eq!(calls[1]["modelSelection"]["model"], "gpt-5.4");
}

#[test]
fn side_chat_creation_refuses_nested_subagent_outdated_and_read_only_hosts() {
    let mut f = Fixture::new();
    for (id, reason) in [
        ("child", "Side chats cannot start side chats."),
        ("agent", "Subagent threads cannot start side chats."),
        (
            "omitted",
            "Side chats are not ready yet. Try again in a moment.",
        ),
    ] {
        assert_eq!(
            BoundThread::capture(&f.client, key(id))
                .expect("bound")
                .fork_unavailable(&f.client),
            Some(reason)
        );
    }
    let snapshot = f.client.store().snapshot();
    let env = &snapshot.environments[&f.parent.key.environment];
    let mut config = env.config.as_deref().expect("config").clone();
    config.environment.capabilities.side_chats = None;
    f.client
        .store()
        .set_config(&f.parent.key.environment, env.session, config);
    assert_eq!(
        f.parent.fork_unavailable(&f.client),
        Some("Update this environment's T3 Code server to use side chats.")
    );
    f.server.set_permissions(&["orchestration:read"]);
    f.pool
        .run_until(f.client.reconnect(&f.parent.key.environment))
        .expect("read-only session");
    f.pool.run_until_stalled();
    let read = BoundThread::capture(&f.client, key("host")).expect("read-only binding");
    assert_eq!(
        read.fork_unavailable(&f.client),
        Some("This connection cannot change threads.")
    );
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn bring_back_waits_for_the_parent_to_be_idle() {
    use OrchestrationV2ShellThreadStatus::*;
    let f = Fixture::new();
    for status in [Queued, Running, Starting, Waiting, Preparing] {
        f.edit_shell(|s| s.threads[0].status = status);
        assert!(!f.parent.main_idle(&f.client));
    }
    f.edit_shell(|s| s.threads[0].status = Idle);
    assert!(f.parent.main_idle(&f.client));
}

#[test]
fn bring_back_revalidates_the_source_target_run_side_relation_and_parent_activity() {
    let mut f = Fixture::new();
    let child = f
        .parent
        .side_chat(&f.client, &key("child").thread)
        .expect("side chat");
    let target = f.parent.key.thread.clone();
    let run = RunId("finished".into());
    let mut data: Value = serde_json::from_str(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2Run.jsonl"
        ))
        .lines()
        .next()
        .expect("sample"),
    )
    .expect("run");
    data["id"] = json!(run);
    data["threadId"] = json!("child");
    data["status"] = json!("completed");
    let run_row = serde_json::from_value(data).expect("run row");
    let lineage = f.parent.shell(&f.client).expect("shell").threads[1]
        .lineage
        .clone();
    f.client
        .store()
        .update_thread(&child.key, child.binding.generation(), |state| {
            let p = Rc::make_mut(state.projection.as_mut().expect("projection"));
            p.thread.lineage = lineage;
            p.runs = vec![run_row];
            true
        });
    assert!(matches!(
        f.pool.run_until(child.merge(
            &f.client,
            Some(&child.key),
            &child,
            &key("other").thread,
            &run
        )),
        Err(ClientError::SessionChanged)
    ));
    assert!(matches!(
        f.pool.run_until(child.merge(
            &f.client,
            Some(&child.key),
            &child,
            &target,
            &RunId("old".into())
        )),
        Err(ClientError::SessionChanged)
    ));
    f.edit_shell(|s| s.threads[0].status = OrchestrationV2ShellThreadStatus::Running);
    assert!(matches!(
        f.pool.run_until(
            f.parent
                .merge(&f.client, Some(&f.parent.key), &child, &target, &run)
        ),
        Err(ClientError::SessionChanged)
    ));
    f.edit_shell(|s| {
        s.threads[0].status = OrchestrationV2ShellThreadStatus::Idle;
        s.threads[1].lineage.side_chat = None;
    });
    assert!(matches!(
        f.pool.run_until(
            f.parent
                .merge(&f.client, Some(&f.parent.key), &child, &target, &run)
        ),
        Err(ClientError::SessionChanged)
    ));
    f.edit_shell(|s| s.threads[1].lineage.side_chat = Some(Some(true)));
    f.client
        .store()
        .update_thread(&child.key, child.binding.generation(), |state| {
            let p = Rc::make_mut(state.projection.as_mut().expect("projection"));
            p.thread.lineage.parent_thread_id = Some(key("other").thread);
            true
        });
    assert!(matches!(
        f.pool.run_until(f.parent.merge(
            &f.client,
            Some(&f.parent.key),
            &child,
            &key("other").thread,
            &run
        )),
        Err(ClientError::SessionChanged)
    ));
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn a_title_read_that_outlives_its_endpoint_reports_the_session_change() {
    let mut f = Fixture::new();
    let reply = f.server.defer_reply("orchestration.getThreadTitles");
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, result) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            done.send(parent.titles(&client, vec![key("child").thread]).await)
                .expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls("orchestration.getThreadTitles").len(), 1);
    f.pool
        .run_until(f.client.reconnect(&f.parent.key.environment))
        .expect("replace session");
    let _ = reply.send(Ok(json!({"child":"Old title"})));
    assert!(matches!(f.finish(result), Err(ClientError::SessionChanged)));
}

#[test]
fn detaching_without_an_active_provider_session_refuses_the_action() {
    let mut f = Fixture::new();
    let result = f
        .pool
        .run_until(f.parent.detach(&f.client, || Some(f.parent.key.clone())));
    assert!(matches!(result, Err(ClientError::SessionChanged)));
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn a_definite_initial_message_refusal_releases_only_the_unused_fork() {
    for uncertain in [false, true] {
        let mut f = Fixture::new();
        f.server.reply(WRITE, Ok(json!({"sequence":2})));
        let answer = if uncertain {
            Ok(json!({"sequence":"invalid acknowledgement"}))
        } else {
            Err(
                json!({"_tag":"OrchestrationV2DispatchCommandError","message":"refused","commandId":"cmd","commandType":"message.dispatch"}),
            )
        };
        f.server.reply(WRITE, answer);
        let cleanup = f.server.defer_reply(WRITE);
        let parent = f.parent.clone();
        let client = f.client.clone();
        let (done, result) = oneshot::channel();
        f.pool
            .spawner()
            .spawn_local(async move {
                done.send(
                    parent
                        .start_side_chat(&client, || Some(parent.key.clone()), "initial")
                        .await,
                )
                .expect("receiver");
            })
            .expect("spawn");
        f.pool.run_until_stalled();
        let fork = f.server.calls(WRITE);
        let target = ThreadId(fork[0]["targetThreadId"].as_str().expect("fork").into());
        f.edit_shell(|s| {
            let mut row = s.threads[1].clone();
            row.id = target.clone();
            s.threads.push(row);
        });
        let outcome = f.finish(result);
        f.pool.run_until_stalled();
        let calls = f.server.calls(WRITE);
        if uncertain {
            assert!(matches!(outcome, Err(ClientError::DeliveryUnknown)));
        } else {
            assert!(
                matches!(outcome, Err(ClientError::Rejected {message, ..}) if message == "refused")
            );
        }
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[2]["threadId"], target.0);
        assert_eq!(calls[2]["type"], "thread.delete");
        assert_eq!(calls[2]["onlyIfUnused"], true);
        cleanup
            .send(Ok(json!({"sequence":"lost cleanup acknowledgement"})))
            .expect("release cleanup");
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(WRITE).len(), 3);
    }
}

#[test]
fn a_mode_acknowledgement_cannot_open_or_seed_a_reparented_child() {
    for reparented in [false, true] {
        let mut f = Fixture::new();
        f.edit_shell(|s| {
            s.threads[0].runtime_mode = t3_contracts::provider_policy::RuntimeMode::ApprovalRequired
        });
        f.server.reply(WRITE, Ok(json!({"sequence":2})));
        let mode = f.server.defer_reply(WRITE);
        let parent = f.parent.clone();
        let client = f.client.clone();
        let selected = Rc::new(RefCell::new(Some(parent.key.clone())));
        let active = selected.clone();
        let (done, result) = oneshot::channel();
        f.pool
            .spawner()
            .spawn_local(async move {
                done.send(
                    parent
                        .start_side_chat(&client, || active.borrow().clone(), "")
                        .await,
                )
                .expect("receiver");
            })
            .expect("spawn");
        f.pool.run_until_stalled();
        let target = ThreadId(
            f.server.calls(WRITE)[0]["targetThreadId"]
                .as_str()
                .expect("fork")
                .into(),
        );
        f.edit_shell(|s| {
            let mut row = s.threads[1].clone();
            row.id = target.clone();
            row.model_selection.model = "child default".into();
            s.threads.push(row);
        });
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(WRITE).len(), 2);
        assert_eq!(f.server.calls(WRITE)[1]["runtimeMode"], "approval-required");
        if reparented {
            f.edit_shell(|s| {
                s.threads
                    .last_mut()
                    .expect("new child")
                    .lineage
                    .parent_thread_id = Some(key("other").thread)
            });
        } else {
            *selected.borrow_mut() = Some(key("other"));
        }
        mode.send(Ok(json!({"sequence":3}))).expect("mode applied");
        assert!(matches!(f.finish(result), Err(ClientError::SessionChanged)));
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(WRITE)[2]["onlyIfUnused"], true);
    }
}

#[test]
fn a_fork_missing_from_the_shell_times_out_without_sending_the_prompt() {
    let mut f = Fixture::new();
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, result) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            done.send(
                parent
                    .start_side_chat(&client, || Some(parent.key.clone()), "never sent")
                    .await,
            )
            .expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    let clock = f.server.platform().fake;
    clock.advance(4999);
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(WRITE).len(), 1);
    clock.advance(1);
    f.pool.run_until_stalled();
    assert!(matches!(
        result.now_or_never(),
        Some(Ok(Err(ClientError::Unsupported(
            "The side chat was created, but it did not reach this client."
        ))))
    ));
    let calls = f.server.calls(WRITE);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["type"], "thread.delete");
    assert_eq!(calls[1]["threadId"], calls[0]["targetThreadId"]);
    assert_eq!(calls[1]["onlyIfUnused"], true);
}

#[test]
fn stale_forks_title_reads_and_child_deletes_do_not_reach_the_new_session() {
    let mut f = Fixture::new();
    f.pool
        .run_until(f.client.reconnect(&f.parent.key.environment))
        .expect("replacement");
    f.pool.run_until_stalled();
    assert!(matches!(
        f.pool.run_until(
            f.parent
                .start_side_chat(&f.client, || Some(f.parent.key.clone()), "")
        ),
        Err(ClientError::SessionChanged)
    ));
    assert!(matches!(
        f.pool
            .run_until(f.parent.titles(&f.client, vec![key("child").thread])),
        Err(ClientError::SessionChanged)
    ));
    assert!(f.server.calls("orchestration.getThreadTitles").is_empty());
    let host = BoundThread::capture(&f.client, key("host")).expect("replacement binding");
    assert!(matches!(
        f.pool.run_until(host.delete_side_chat(
            &f.client,
            Some(&host.key),
            &key("foreign").thread,
            false
        )),
        Err(ClientError::SessionChanged)
    ));
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn a_requested_worktree_blocks_forking_until_setup_finishes_or_the_tree_exists() {
    use OrchestrationV2RunStatus::*;
    let f = Fixture::new();
    let mut run: Value = serde_json::from_str(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2Run.jsonl"
        ))
        .lines()
        .next()
        .expect("sample"),
    )
    .expect("run");
    run["id"] = json!("worktree-run");
    run["workspacePreparation"] = json!({"type":"worktree","baseRef":"main"});
    for (status, has_worktree, requested, blocked) in [
        (Preparing, false, true, true),
        (Interrupted, false, true, true),
        (Failed, false, true, true),
        (Preparing, true, true, false),
        (Completed, false, true, false),
        (Preparing, false, false, false),
    ] {
        f.edit_shell(|s| {
            s.threads[0].worktree_path =
                has_worktree.then(|| serde_json::from_value(json!("worktree")).expect("path"))
        });
        let mut row: OrchestrationV2Run = serde_json::from_value(run.clone()).expect("run");
        row.status = status;
        if !requested {
            row.workspace_preparation = None;
        }
        f.client
            .store()
            .update_thread(&f.parent.key, f.parent.binding.generation(), |s| {
                Rc::make_mut(s.projection.as_mut().expect("live")).runs = vec![row];
                true
            });
        assert_eq!(
            f.parent.fork_unavailable(&f.client),
            blocked.then_some("Available once the thread's worktree is set up.")
        );
    }
}

#[test]
fn delegated_threads_cannot_start_side_chats() {
    let f = Fixture::new();
    f.edit_shell(|s| {
        s.threads[0].delegated_from = Some(
            serde_json::from_value(
                json!({"environmentId":"remote","threadId":"p","title":"Delegator"}),
            )
            .expect("delegated"),
        );
    });
    let reason = f.parent.fork_unavailable(&f.client);
    assert_eq!(reason, Some("Subagent threads cannot start side chats."));
    let delegated = f.parent.shell(&f.client).expect("shell").threads[0]
        .delegated_from
        .clone();
    f.edit_shell(|s| s.threads[0].delegated_from = None);
    f.client
        .store()
        .update_thread(&f.parent.key, f.parent.binding.generation(), |s| {
            Rc::make_mut(s.projection.as_mut().expect("projection"))
                .thread
                .delegated_from = delegated;
            true
        });
    assert_eq!(
        f.parent.fork_unavailable(&f.client),
        Some("Subagent threads cannot start side chats.")
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StartOutcome {
    NotSent,
    Rejected,
    Unknown,
    AcknowledgedAfterSwitch,
    DisconnectedInFlight,
}

fn check_start_write(step: usize, outcome: StartOutcome) {
    use StartOutcome::*;
    const COMMANDS: [&str; 3] = ["thread.fork", "thread.runtime-mode.set", "message.dispatch"];
    let mut f = Fixture::new();
    let drafts = f.client.composer_drafts();
    let thread = drafts.thread_draft_key(&f.parent.key);
    drafts
        .update(|doc| {
            doc["draftsByThreadKey"][&thread]["runtimeMode"] = json!("approval-required");
            Ok(())
        })
        .expect("thread mode");
    let selected = Rc::new(RefCell::new(Some(f.parent.key.clone())));
    let mut ack = None;
    for i in 0..=step {
        if i == step && outcome == NotSent {
            // Close the endpoint before this write can reach the transport.
            if i == 0 {
                f.server.disconnect_sockets();
                f.pool.run_until_stalled();
            }
        } else if i + 1 == step && outcome == NotSent {
            f.server
                .reply_then_disconnect(WRITE, json!({"sequence":i+1}));
        } else if i < step {
            f.server.reply(WRITE, Ok(json!({"sequence":i+1})));
        } else {
            ack = Some(f.server.defer_reply(WRITE));
        }
    }
    let active = selected.clone();
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, recv) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            let result = parent
                .start_side_chat(&client, || active.borrow().clone(), "one prompt")
                .await;
            done.send(result).expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    let fork = f.server.calls(WRITE);
    let target = fork
        .first()
        .map(|c| ThreadId(c["targetThreadId"].as_str().expect("target").into()));
    if let Some(target) = &target {
        f.edit_shell(|s| {
            let mut row = s.threads[1].clone();
            row.id = target.clone();
            s.threads.push(row);
        });
        f.pool.run_until_stalled();
    }
    if let Some(ack) = ack {
        assert_eq!(f.server.calls(WRITE)[step]["type"], COMMANDS[step]);
        match outcome {
            AcknowledgedAfterSwitch => {
                *selected.borrow_mut() = Some(key("other"));
                ack.send(Ok(json!({"sequence":9}))).expect("ack");
            }
            Rejected => ack.send(Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"refused","commandId":"cmd","commandType":COMMANDS[step]}))).expect("refusal"),
            Unknown => ack.send(Ok(json!({"sequence":"unreadable"}))).expect("lost ack"),
            DisconnectedInFlight => f.server.disconnect_sockets(),
            NotSent => unreachable!(),
        }
    }
    let result = f.finish(recv);
    let expected = match outcome {
        NotSent => matches!(result, Err(ClientError::SessionChanged)),
        Rejected => {
            matches!(&result, Err(ClientError::Rejected {message, ..}) if message == "refused")
        }
        Unknown | DisconnectedInFlight if step == 1 => matches!(
            result,
            Err(ClientError::Unsupported(
                "Could not set the side chat's permission mode."
            ))
        ),
        Unknown | DisconnectedInFlight => matches!(result, Err(ClientError::DeliveryUnknown)),
        AcknowledgedAfterSwitch if step == 2 => result.as_ref().ok() == target.as_ref(),
        AcknowledgedAfterSwitch => matches!(result, Err(ClientError::SessionChanged)),
    };
    assert!(expected, "{step} {outcome:?}: {result:?}");
    f.pool.run_until_stalled();
    if matches!(outcome, NotSent | DisconnectedInFlight) {
        f.pool
            .run_until(f.client.reconnect(&f.parent.key.environment))
            .expect("replace endpoint");
        f.pool.run_until_stalled();
    }
    let writes = f.server.calls(WRITE);
    let sent = if outcome == NotSent { step } else { step + 1 };
    for (write, command) in writes.iter().zip(&COMMANDS).take(sent) {
        assert_eq!(write["type"], *command);
    }
    let discarded = match outcome {
        NotSent | DisconnectedInFlight => false, // Cleanup cannot use a replacement session.
        Rejected | Unknown => step > 0,
        AcknowledgedAfterSwitch => step < 2,
    };
    assert_eq!(
        writes.len(),
        sent + usize::from(discarded),
        "{step} {outcome:?}: {writes:?}"
    );
    if discarded {
        let delete = &writes[sent];
        assert_eq!(delete["type"], "thread.delete");
        assert_eq!(delete["threadId"], target.expect("fork").0);
        assert_eq!(delete["onlyIfUnused"], true);
    }
}

#[test]
fn start_write_outcomes_preserve_delivery_and_only_discard_an_acknowledged_fork() {
    for step in 0..3 {
        for outcome in [
            StartOutcome::NotSent,
            StartOutcome::Rejected,
            StartOutcome::Unknown,
            StartOutcome::AcknowledgedAfterSwitch,
            StartOutcome::DisconnectedInFlight,
        ] {
            check_start_write(step, outcome);
        }
    }
}

#[test]
fn empty_prompt_seeds_child_model() {
    let mut f = Fixture::new();
    f.server.reply(WRITE, Ok(json!({"sequence":2})));
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, result) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            done.send(
                parent
                    .start_side_chat(&client, || Some(parent.key.clone()), "")
                    .await,
            )
            .expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    let target = ThreadId(
        f.server.calls(WRITE)[0]["targetThreadId"]
            .as_str()
            .expect("fork")
            .into(),
    );
    f.edit_shell(|s| {
        let mut row = s.threads[1].clone();
        row.id = target.clone();
        row.model_selection.model = "child default".into();
        s.threads.push(row);
    });
    let outcome = f.finish(result);
    let child = ThreadKey {
        environment: f.parent.key.environment.clone(),
        thread: target,
    };
    assert!(outcome.is_ok());
    let drafts = f.client.composer_drafts();
    let draft_key = drafts.thread_draft_key(&child);
    let mut stored = Value::Null;
    drafts
        .update(|doc| {
            stored = doc["draftsByThreadKey"][draft_key.as_str()].clone();
            Ok(())
        })
        .expect("read drafts");
    assert!(
        stored.to_string().contains("gpt-5.4"),
        "seed not stored: {stored}"
    );
}

#[test]
fn detach_every_session() {
    let mut f = Fixture::new();
    let sample: Value = serde_json::from_str(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2ProviderSession.jsonl"
        ))
        .lines()
        .next()
        .expect("sample"),
    )
    .expect("session");
    let sessions = ["one", "two"].map(|id| {
        let mut v = sample.clone();
        v["id"] = json!(id);
        v["status"] = json!("ready");
        serde_json::from_value(v).expect("session row")
    });
    f.client
        .store()
        .update_thread(&f.parent.key, f.parent.binding.generation(), |s| {
            Rc::make_mut(s.projection.as_mut().expect("projection")).provider_sessions =
                sessions.to_vec();
            true
        });
    f.server.reply(WRITE, Ok(json!({"sequence":2})));
    f.server.reply(WRITE, Ok(json!({"sequence":3})));
    let result = f
        .pool
        .run_until(f.parent.detach(&f.client, || Some(f.parent.key.clone())));
    let calls = f.server.calls(WRITE);
    assert!(result.is_ok());
    assert_ne!(calls[0]["commandId"], calls[1]["commandId"]);
    assert_eq!(calls[0]["providerSessionId"], "one");
    assert_eq!(calls[1]["providerSessionId"], "two");
    assert_eq!(calls.len(), 2);
}

#[test]
fn child_message_uses_the_child_model() {
    let mut f = Fixture::new();
    let snapshot = f.client.store().snapshot();
    let env = &snapshot.environments[&f.parent.key.environment];
    let mut cfg = env.config.as_deref().expect("config").clone();
    cfg.providers.0 =
        vec![serde_json::from_value(json!({
        "instanceId":"codex","driver":"codex","enabled":true,"installed":true,"version":null,
        "status":"ready","auth":{"status":"authenticated"},"checkedAt":"","models":[
            {"slug":"gpt-5.4","name":"Parent","isCustom":false,"capabilities":null},
            {"slug":"child default","name":"Child","isCustom":false,"capabilities":null}
        ],"slashCommands":[],"skills":[]
    })).expect("provider")];
    f.client
        .store()
        .set_config(&f.parent.key.environment, env.session, cfg);
    f.client
        .store()
        .update_thread(&key("child"), f.parent.binding.generation(), |s| {
            Rc::make_mut(s.projection.as_mut().expect("projection"))
                .thread
                .model_selection
                .model = "child default".into();
            true
        });
    f.server.reply(WRITE, Ok(json!({"sequence":2})));
    let result = f.pool.run_until(f.parent.send_side_message(
        &f.client,
        Some(&f.parent.key),
        &key("child").thread,
        "hello",
    ));
    let calls = f.server.calls(WRITE);
    assert_ne!(
        f.client
            .composer_models(&f.parent.key)
            .snapshot()
            .selection
            .model,
        "child default"
    );
    assert!(result.is_ok());
    assert_eq!(calls[0]["modelSelection"]["model"], "child default");
}

#[test]
fn a_side_chat_of_another_parent_referenced_by_a_transfer_stays_a_transfer() {
    let f = Fixture::new();
    let mut value: Value = serde_json::from_str(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2ContextTransfer.jsonl"
        ))
        .lines()
        .next()
        .expect("sample"),
    )
    .expect("transfer");
    value["sourceThreadId"] = json!("host");
    value["targetThreadId"] = json!("foreign");
    f.client
        .store()
        .update_thread(&f.parent.key, f.parent.binding.generation(), |state| {
            Rc::make_mut(state.projection.as_mut().expect("projection")).context_transfers =
                vec![serde_json::from_value(value).expect("transfer")];
            true
        });
    let graph = f.parent.lineage(&f.client);
    assert_eq!(
        graph
            .rows
            .iter()
            .find(|r| r.target == key("foreign"))
            .expect("related thread")
            .kind,
        Relation::Transfer
    );
}

#[test]
fn a_changed_or_unrelated_side_turn_cannot_be_stopped() {
    let mut f = Fixture::new();
    let mut run: Value = serde_json::from_str(
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2Run.jsonl"
        ))
        .lines()
        .next()
        .expect("sample"),
    )
    .expect("run");
    run["id"] = json!("running");
    run["threadId"] = json!("child");
    run["status"] = json!("running");
    f.client
        .store()
        .update_thread(&key("child"), f.parent.binding.generation(), |state| {
            Rc::make_mut(state.projection.as_mut().expect("projection")).runs =
                vec![serde_json::from_value(run).expect("run")];
            true
        });
    for (id, selected, requested) in [
        ("child", "host", "previous"),
        ("child", "other", "running"),
        ("foreign", "host", "running"),
    ] {
        let r = f.pool.run_until(f.parent.stop_side_chat(
            &f.client,
            Some(&key(selected)),
            &key(id).thread,
            &RunId(requested.into()),
        ));
        assert!(matches!(r, Err(ClientError::SessionChanged)));
    }
    f.edit_shell(|s| s.threads[1].lineage.parent_thread_id = Some(key("other").thread));
    let stale = f.pool.run_until(f.parent.stop_side_chat(
        &f.client,
        Some(&f.parent.key),
        &key("child").thread,
        &RunId("running".into()),
    ));
    assert!(matches!(stale, Err(ClientError::SessionChanged)));
    assert!(f.server.calls(WRITE).is_empty());
}

#[test]
fn pending_question_answer_does_not_override_the_parent_runtime_mode() {
    let mut f = Fixture::new();
    let at = crate::testing::environment::NOW;
    f.client.store().update_thread(&f.parent.key, f.parent.binding.generation(), |state| {
        let projection = Rc::make_mut(state.projection.as_mut().expect("projection"));
        projection.runtime_requests = serde_json::from_value(json!([{"id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
            "kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},"createdAt":at,"resolvedAt":null}])).expect("request");
        projection.turn_items = serde_json::from_value(json!([{"type":"user_input_request","id":"item","threadId":"host","runId":null,
            "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"running","title":null,
            "startedAt":null,"completedAt":null,"updatedAt":at,"requestId":"request","questions":[{"id":"scope","header":"Scope","question":"Which scope?","options":[]}]}])).expect("question");
        true
    });
    let question = f
        .client
        .pending_user_input(&f.parent.key)
        .view()
        .expect("pending input");
    let drafts = f.client.composer_drafts();
    let thread = drafts.thread_draft_key(&f.parent.key);
    assert_eq!(
        drafts.editor_draft_key(&f.parent.key),
        question.question_draft_key
    );
    assert_ne!(thread, question.question_draft_key);
    drafts
        .update(|doc| {
            doc["draftsByThreadKey"][&thread]["runtimeMode"] = json!("approval-required");
            Ok(())
        })
        .expect("thread permission mode");
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, recv) = oneshot::channel();
    f.pool
        .spawner()
        .spawn_local(async move {
            done.send(
                parent
                    .start_side_chat(&client, || Some(parent.key.clone()), "hello")
                    .await,
            )
            .expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    let target = f.server.calls(WRITE)[0]["targetThreadId"]
        .as_str()
        .expect("fork")
        .to_owned();
    f.edit_shell(|s| {
        let mut child = s.threads[1].clone();
        child.id = ThreadId(target.clone());
        s.threads.push(child);
    });
    assert_eq!(f.finish(recv).expect("started").0, target);
    let calls = f.server.calls(WRITE);
    assert_eq!(calls[1]["type"], "thread.runtime-mode.set");
    assert_eq!(calls[1]["runtimeMode"], "approval-required");
    assert_eq!(calls[2]["type"], "message.dispatch");
}

fn put_agent(fixture: &Fixture, change: impl FnOnce(&mut Value)) {
    let mut agent = json!({
        "id":"task", "threadId":"host", "runId":"owning-run", "parentNodeId":"node",
        "origin":"app_owned", "createdBy":"agent", "driver":"codex", "providerInstanceId":"codex",
        "providerThreadId":null, "childThreadId":"agent", "nativeTaskRef":null, "prompt":"Review",
        "title":"Subagent: /root/code_review", "model":null, "status":"running",
        "startedAt":"2026-01-01T00:00:00Z", "completedAt":null, "updatedAt":"2026-01-01T00:00:00Z",
        "result":null
    });
    change(&mut agent);
    fixture.client.store().update_thread(
        &fixture.parent.key,
        fixture.parent.binding.generation(),
        |state| {
            Rc::make_mut(state.projection.as_mut().expect("live")).subagents =
                vec![serde_json::from_value(agent).expect("agent projection")];
            true
        },
    );
}

fn lineage_stop_for(fixture: &Fixture) -> Option<LineageStop> {
    fixture
        .parent
        .lineage(&fixture.client)
        .rows
        .into_iter()
        .find(|row| row.target == key("agent"))?
        .stop
}

#[test]
fn app_agent_stop_revalidates_its_child_run_after_a_definite_refusal() {
    for changes_run in [false, true] {
        let mut fixture = Fixture::new();
        fixture
            .edit_shell(|shell| shell.threads[5].active_run_id = Some(RunId("child-run".into())));
        put_agent(&fixture, |_| {});
        let stop = lineage_stop_for(&fixture).expect("stop available");
        let ack = fixture.server.defer_reply(WRITE);
        let runtime = fixture.client.clone();
        let parent = fixture.parent.clone();
        let (sender, result) = oneshot::channel();
        fixture
            .pool
            .spawner()
            .spawn_local(async move {
                let _ = sender.send(
                    parent
                        .stop_lineage(&runtime, || Some(key("host")), &stop)
                        .await,
                );
            })
            .expect("spawn stop");
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(WRITE)[0]["runId"], "owning-run");
        if changes_run {
            fixture
                .edit_shell(|shell| shell.threads[5].active_run_id = Some(RunId("new-run".into())));
        }
        let refusal = json!({
            "_tag":"OrchestrationV2DispatchCommandError", "message":"unsupported",
            "commandId":"cmd", "commandType":"subagent.stop"
        });
        ack.send(Err(refusal)).expect("refuse parent stop");
        let result = fixture.finish(result);
        let writes = fixture.server.calls(WRITE);
        if changes_run {
            assert!(matches!(result, Err(ClientError::SessionChanged)));
            assert_eq!(writes.len(), 1);
        } else {
            assert!(result.is_ok());
            assert_eq!(writes.len(), 2);
            assert_eq!(writes[1]["threadId"], "agent");
            assert_eq!(writes[1]["runId"], "child-run");
        }
    }
}

#[test]
fn a_restarted_app_agent_shows_live_activity_and_stops_only_the_new_child_run() {
    let mut fixture = Fixture::new();
    fixture.edit_shell(|shell| {
        let child = &mut shell.threads[5];
        child.active_run_id = Some(RunId("child-restart".into()));
        child.activity_run_status = Some(Some(ThreadShellActivityRunStatus::Running));
        child.activity_run_started_at = Some(Some(t3_contracts::wire::WireDateTime(
            "2026-01-01T00:00:03.000Z".into(),
        )));
    });
    put_agent(&fixture, |agent| {
        agent["status"] = json!("completed");
        agent["completedAt"] = json!("2026-01-01T00:00:01.000Z");
    });
    let lineage = fixture.parent.lineage(&fixture.client);
    let agent = lineage
        .agents
        .iter()
        .find(|agent| agent.id == "task")
        .expect("task");
    assert_eq!(agent.status, OrchestrationV2TurnItemStatus::Running);
    assert_eq!(
        agent.started_at.as_ref().map(|date| date.0.as_str()),
        Some("2026-01-01T00:00:03.000Z")
    );
    assert_eq!(agent.completed_at, None);

    let stop = lineage_stop_for(&fixture).expect("live child offers stop");
    fixture
        .pool
        .run_until(
            fixture
                .parent
                .stop_lineage(&fixture.client, || Some(key("host")), &stop),
        )
        .expect("stop acknowledged");
    let calls = fixture.server.calls(WRITE);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], "run.interrupt");
    assert_eq!(calls[0]["threadId"], "agent");
    assert_eq!(calls[0]["runId"], "child-restart");
    assert_eq!(calls[0]["holdQueue"], true);
}

#[test]
fn an_ambiguous_parent_stop_prevents_a_second_child_write() {
    let mut fixture = Fixture::new();
    fixture.edit_shell(|shell| shell.threads[5].active_run_id = Some(RunId("child-run".into())));
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("stop available");
    fixture.server.reply(WRITE, Ok(json!({"sequence":"bad"})));
    assert!(matches!(
        fixture.pool.run_until(fixture.parent.stop_lineage(
            &fixture.client,
            || Some(key("host")),
            &stop
        )),
        Err(ClientError::DeliveryUnknown),
    ));
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn a_stale_or_wrong_selection_cannot_send_a_lineage_stop() {
    let mut fixture = Fixture::new();
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("stop available");
    assert!(matches!(
        fixture.pool.run_until(fixture.parent.stop_lineage(
            &fixture.client,
            || Some(key("other")),
            &stop
        )),
        Err(ClientError::SessionChanged),
    ));
    put_agent(&fixture, |a| a["runId"] = json!("replacement-run"));
    assert!(matches!(
        fixture.pool.run_until(fixture.parent.stop_lineage(
            &fixture.client,
            || Some(key("host")),
            &stop
        )),
        Err(ClientError::SessionChanged),
    ));
    assert!(fixture.server.calls(WRITE).is_empty());
}

#[test]
fn native_agent_stop_requires_claude_active_status_and_a_strong_native_id() {
    let fixture = Fixture::new();
    for (driver, status, strength, native_id, started, run, visible) in [
        (
            "claudeAgent",
            "running",
            "strong",
            Some("task-id"),
            true,
            true,
            true,
        ),
        (
            "codex",
            "running",
            "strong",
            Some("task-id"),
            true,
            true,
            false,
        ),
        (
            "claudeAgent",
            "running",
            "weak",
            Some("task-id"),
            true,
            true,
            false,
        ),
        ("claudeAgent", "running", "strong", None, true, true, false),
        (
            "claudeAgent",
            "running",
            "strong",
            Some("task-id"),
            false,
            true,
            false,
        ),
        (
            "claudeAgent",
            "running",
            "strong",
            Some("task-id"),
            true,
            false,
            false,
        ),
        (
            "claudeAgent",
            "completed",
            "strong",
            Some("task-id"),
            true,
            true,
            false,
        ),
    ] {
        put_agent(&fixture, |agent| {
            agent["origin"] = json!("provider_native");
            agent["driver"] = json!(driver);
            agent["status"] = json!(status);
            agent["nativeTaskRef"] =
                json!({"driver": driver, "strength": strength, "nativeId": native_id});
            if !started {
                agent["startedAt"] = Value::Null;
            }
            if !run {
                agent["runId"] = Value::Null;
            }
        });
        assert_eq!(
            lineage_stop_for(&fixture).is_some(),
            visible,
            "{driver}/{status}/{strength}/{native_id:?}/{started}/{run}"
        );
    }
}

#[test]
fn a_native_agent_stop_never_interrupts_the_child_run() {
    let mut fixture = Fixture::new();
    fixture.edit_shell(|shell| shell.threads[5].active_run_id = Some(RunId("child-run".into())));
    put_agent(&fixture, |agent| {
        agent["origin"] = json!("provider_native");
        agent["driver"] = json!("claudeAgent");
        agent["nativeTaskRef"] =
            json!({"driver":"claudeAgent","strength":"strong","nativeId":"task-id"});
    });
    let stop = lineage_stop_for(&fixture).expect("native stop visible");
    fixture
        .pool
        .run_until(
            fixture
                .parent
                .stop_lineage(&fixture.client, || Some(key("host")), &stop),
        )
        .expect("native stop");
    let calls = fixture.server.calls(WRITE);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], "subagent.stop");
    assert_eq!(calls[0]["threadId"], "host");
    assert_eq!(calls[0]["runId"], "owning-run");
    assert_eq!(calls[0]["subagentId"], "task");
}

#[test]
fn permission_write_outcomes_keep_the_draft_and_fence_message_delivery() {
    for (mode_ack, message_ack, expected_writes, uncertain_message) in
        [("unknown", "ok", 1, false), ("ok", "unknown", 2, true)]
    {
        let mut fixture = Fixture::new();
        let child = fixture
            .parent
            .side_chat(&fixture.client, &key("child").thread)
            .expect("bound child");
        fixture
            .pool
            .run_until(fixture.client.composer_drafts().load())
            .expect("draft writable");
        fixture
            .parent
            .set_side_chat_mode(
                &fixture.client,
                Some(&key("host")),
                &child,
                RuntimeMode::ApprovalRequired,
            )
            .expect("stage permission mode");
        assert_eq!(
            child
                .side_chat_modes(&fixture.client)
                .expect("modes")
                .selected,
            RuntimeMode::ApprovalRequired,
        );
        let input = fixture
            .parent
            .prepare_side_message(
                &fixture.client,
                Some(&key("host")),
                child,
                "question".into(),
            )
            .expect("submission");
        for ack in [mode_ack, message_ack] {
            fixture.server.reply(
                WRITE,
                Ok(if ack == "ok" {
                    json!({"sequence": 3})
                } else {
                    json!({"sequence": "lost"})
                }),
            );
        }
        let Err(error) = fixture.pool.run_until(fixture.parent.send_side_submission(
            &fixture.client,
            || Some(key("host")),
            input,
        )) else {
            panic!("a reply was lost");
        };
        assert!(matches!(error.error, ClientError::DeliveryUnknown));
        assert_eq!(error.message_may_have_been_sent, uncertain_message);
        let writes = fixture.server.calls(WRITE);
        assert_eq!(writes.len(), expected_writes);
        assert_eq!(writes[0]["type"], "thread.runtime-mode.set");
        assert_eq!(writes[0]["threadId"], "child");
        if let Some(message) = writes.get(1) {
            assert_eq!(message["type"], "message.dispatch");
            assert_eq!(message["threadId"], "child");
        }
    }
}

#[test]
fn relationship_titles_and_hidden_filter_match_typescript() {
    use crate::thread_views::threads::subagent_display::format_subagent_display_title;
    use std::process::Command;
    let package =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../packages/client-runtime");
    let fixture = Fixture::new();
    fixture.edit_shell(|shell| {
        shell.threads[0].lineage.parent_thread_id = Some(ThreadId("absent".into()));
        shell.threads[0].lineage.relationship_to_parent =
            Some(AppThreadLineageRelationshipToParent::Fork);
        shell.threads[2].tags = Some(Some(t3_contracts::thread_tags::StoredThreadTags(vec![
            "private".into(),
        ])));
        shell.threads.retain(|row| row.id.0 != "agent");
    });
    put_agent(&fixture, |_| {});
    let shell = fixture.parent.shell(&fixture.client).expect("shell");
    let projection = fixture
        .parent
        .projection(&fixture.client)
        .expect("projection");
    let titles = [
        "Subagent: /root/code_review",
        "sUbAgEnT:\u{00a0}Free name",
        "/root/team/check_files/",
        "/root//double",
        "/root/build\u{feff}agent",
        "/root/\u{0085}",
    ];
    let input = json!({ "threads": shell.threads, "projection": projection, "titles": titles });
    let oracle = r#"
        import { formatSubagentDisplayTitle } from './src/state/subagentDisplay.ts';
        import { hiddenThreadKeys } from './src/state/threadTagFilter.ts';
        import { threadKey } from './src/state/entities.ts';
        import { deriveThreadRelationshipGraph, immediateThreadRelationships, isParentThreadRelationship } from './src/state/threadRelationships.ts';
        const input = JSON.parse(process.argv[1]);
        const environmentId = 'local';
        const graph = deriveThreadRelationshipGraph(input);
        const hiddenKeys = hiddenThreadKeys([{ environmentId, threads: input.threads, hiddenTags: ['private'] }]);
        const threads = immediateThreadRelationships(graph, 'host').filter(({threadId, edge}) =>
            !hiddenKeys.has(threadKey({ environmentId, threadId })) &&
            !(graph.nodes.get(threadId)?.missing === true &&
                (edge.kind !== 'subagent' || isParentThreadRelationship(edge, 'host')))
        ).map(row => row.threadId).sort();
        console.log(JSON.stringify({threads, titles: input.titles.map(formatSubagentDisplayTitle)}));
    "#;
    let output = Command::new("node")
        .current_dir(package)
        .args([
            "--experimental-strip-types",
            "--input-type=module",
            "-e",
            oracle,
            &input.to_string(),
        ])
        .output()
        .expect("Node runs the TypeScript references");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).expect("oracle result");
    let hidden = hidden_keys(
        &[FilterEnvironment {
            environment: &fixture.parent.key.environment,
            threads: shell.threads.iter().map(Into::into).collect(),
            hidden_tags: Some(&["private".into()]),
        }],
        &BTreeSet::new(),
        &BTreeSet::new(),
        true,
    );
    let mut visible = lineage_filtered(
        &fixture.parent.key,
        &shell,
        Some(&projection),
        &hidden,
        true,
    )
    .rows
    .into_iter()
    .map(|row| row.target.thread.0)
    .collect::<Vec<_>>();
    visible.sort();
    assert_eq!(json!(visible), expected["threads"]);
    assert_eq!(
        json!(titles.map(format_subagent_display_title)),
        expected["titles"]
    );
}

#[test]
fn side_chat_submission_reserves_and_consumes_only_its_own_attachments() {
    use crate::thread_views::composer::web_content::add_images;
    for receipt in ["accepted", "lost", "refused"] {
        let mut fixture = Fixture::new();
        let drafts = fixture.client.composer_drafts();
        fixture
            .pool
            .run_until(drafts.load())
            .expect("draft storage");
        let child = fixture
            .parent
            .side_chat(&fixture.client, &key("child").thread)
            .expect("child");
        let add = |document: &mut Value, key: &ThreadKey, id: &str| {
            let draft_key = drafts.thread_draft_key(key);
            add_images(
                document,
                &draft_key,
                &[json!({
                    "id":format!("draft-{id}"), "type":"image","name":"photo.png",
                    "mimeType":"image/png","sizeBytes":68,"previewUrl":"",
                    "uploadedAttachmentId":id, "uploadEnvironmentId":"local"
                })],
                true,
            );
        };
        drafts
            .update(|doc| {
                add(doc, &key("child"), "child-asset");
                add(doc, &key("host"), "parent-asset");
                Ok(())
            })
            .expect("stage distinct attachments");
        let prepare = || {
            fixture.parent.prepare_side_message(
                &fixture.client,
                Some(&key("host")),
                child.clone(),
                String::new(),
            )
        };
        let message = prepare().expect("attachment-only message");
        assert!(matches!(prepare(), Err(ClientError::InvalidPayload(_))));
        fixture.server.reply(
            "assets.createUrl",
            Ok(json!({"relativeUrl":"/api/assets/photo","expiresAt":1})),
        );
        match receipt {
            "accepted" => fixture.server.reply(WRITE, Ok(json!({"sequence":4}))),
            "lost" => fixture.server.reply(WRITE, Ok(json!({"sequence":"bad"}))),
            _ => fixture.server.reply(
                WRITE,
                Err(json!({
                    "_tag":"OrchestrationV2DispatchCommandError","message":"refused",
                    "commandId":"cmd","commandType":"message.dispatch"
                })),
            ),
        }
        let result = fixture.pool.run_until(fixture.parent.send_side_submission(
            &fixture.client,
            || Some(key("host")),
            message,
        ));
        match receipt {
            "accepted" => assert!(result.is_ok(), "{:?}", result.err().map(|e| e.error)),
            "lost" => assert!(matches!(
                result,
                Err(SideChatSendError {
                    error: ClientError::DeliveryUnknown,
                    message_may_have_been_sent: true,
                })
            )),
            _ => assert!(matches!(
                result,
                Err(SideChatSendError {
                    error: ClientError::Rejected { .. },
                    message_may_have_been_sent: false,
                })
            )),
        }
        let calls = fixture.server.calls(WRITE);
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["threadId"], "child");
        assert_eq!(calls[0]["attachments"][0]["id"], "child-asset");
        assert_eq!(
            calls[0]["context"]["records"][0]["attachmentId"],
            "child-asset"
        );
        let parent = fixture
            .client
            .composer_attachments(&ComposerTarget::Thread(key("host")))
            .expect("parent attachments");
        let child = fixture
            .client
            .composer_attachments(&ComposerTarget::Thread(key("child")))
            .expect("child attachments");
        assert_eq!(parent.items().len(), 1);
        assert_eq!(child.items().len(), usize::from(receipt == "refused"));
        assert!(!child.side_chat_sending());
    }
}

#[test]
fn mode_acknowledgement_cannot_send_to_a_replaced_side_chat() {
    let mut fixture = Fixture::new();
    let child = fixture
        .parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("bound child");
    fixture
        .pool
        .run_until(fixture.client.composer_drafts().load())
        .expect("drafts");
    assert!(matches!(
        fixture.parent.set_side_chat_mode(
            &fixture.client,
            Some(&key("other")),
            &child,
            RuntimeMode::ApprovalRequired
        ),
        Err(ClientError::SessionChanged)
    ));
    fixture
        .parent
        .set_side_chat_mode(
            &fixture.client,
            Some(&key("host")),
            &child,
            RuntimeMode::ApprovalRequired,
        )
        .expect("set mode");
    let submission = fixture
        .parent
        .prepare_side_message(&fixture.client, Some(&key("host")), child, "payload".into())
        .expect("prepare message");
    let ack = fixture.server.defer_reply(WRITE);
    let parent = fixture.parent.clone();
    let runtime = fixture.client.clone();
    let (send, result) = oneshot::channel();
    fixture
        .pool
        .spawner()
        .spawn_local(async move {
            let _ = send.send(
                parent
                    .send_side_submission(&runtime, || Some(key("host")), submission)
                    .await,
            );
        })
        .expect("spawn message");
    fixture.pool.run_until_stalled();
    assert_eq!(
        fixture.server.calls(WRITE)[0]["type"],
        "thread.runtime-mode.set"
    );
    fixture.edit_shell(|shell| {
        shell.threads[1].lineage.parent_thread_id = Some(ThreadId("other".into()))
    });
    ack.send(Ok(json!({"sequence":1})))
        .expect("acknowledge mode write");
    assert!(matches!(
        fixture.finish(result),
        Err(SideChatSendError {
            error: ClientError::SessionChanged,
            message_may_have_been_sent: false,
        })
    ));
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn a_child_with_multiple_agent_records_stops_the_record_shown_by_lineage() {
    let mut fixture = Fixture::new();
    fixture.server.reply(
        "orchestration.getThreadProjection",
        Ok(crate::testing::environment::projection(
            "agent",
            "Agent",
            json!([]),
            json!([]),
        )),
    );
    put_agent(&fixture, |_| {});
    fixture.client.store().update_thread(
        &fixture.parent.key,
        fixture.parent.binding.generation(),
        |state| {
            let agents = &mut Rc::make_mut(state.projection.as_mut().expect("live")).subagents;
            let mut newer = agents[0].clone();
            newer.id = IdOrIndex::Id(NodeId("newer-task".into()));
            newer.run_id = Some(IdOrIndex::Id(RunId("newer-run".into())));
            agents.push(newer);
            true
        },
    );
    let stop = lineage_stop_for(&fixture).expect("stop from row");
    fixture
        .pool
        .run_until(
            fixture
                .parent
                .stop_lineage(&fixture.client, || Some(key("host")), &stop),
        )
        .expect("stop succeeded");
    let calls = fixture.server.calls(WRITE);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["subagentId"], "newer-task");
    assert_eq!(calls[0]["runId"], "newer-run");
}

#[test]
fn side_chat_permission_options_match_the_typescript_provider_and_policy_rules() {
    let fixture = Fixture::new();
    let child = fixture
        .parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("child");
    let cases = json!([
        {"supported": [], "policy": null},
        {"supported": ["auto", "approval-required"], "policy": null},
        {"supported": ["approval-required", "auto-accept-edits", "full-access"],
         "policy": {"organization":"Acme","lockedSettings":[],"limits":{"maxRuntimeMode":"auto-accept-edits"}}}
    ]);
    let oracle = r#"
        import { resolveCompatibleRuntimeMode, resolveRuntimeModeOptions } from '../../apps/web/src/components/chat/runtimeModeConfig.ts';
        const cases = JSON.parse(process.argv[1]);
        console.log(JSON.stringify(cases.map(({ supported, policy }) => {
            const { modes, mode } = resolveCompatibleRuntimeMode('full-access', supported);
            return [mode, resolveRuntimeModeOptions(modes, policy ?? undefined).map(option =>
                [option.mode, option.disabledReason ?? null])];
        })));
    "#;
    let output = std::process::Command::new("node")
        .current_dir(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../packages/client-runtime"),
        )
        .args([
            "--experimental-strip-types",
            "--input-type=module",
            "-e",
            oracle,
            &cases.to_string(),
        ])
        .output()
        .expect("run mode oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).expect("mode oracle response");
    for (index, case) in cases.as_array().expect("cases").iter().enumerate() {
        let snapshot = fixture.client.store().snapshot();
        let mut config = snapshot.environments[&child.key.environment]
            .config
            .as_deref()
            .expect("config")
            .clone();
        config.managed_policy = serde_json::from_value(case["policy"].clone()).expect("policy");
        config.providers.0 =
            vec![serde_json::from_value(json!({
            "instanceId":"codex","driver":"codex","enabled":true,"installed":true,
            "version":null,"status":"ready","auth":{"status":"authenticated"},"checkedAt":"",
            "models":[{"slug":"gpt-5.4","name":"GPT 5.4","isCustom":false,"capabilities":null}],
            "slashCommands":[],"skills":[],"supportedRuntimeModes":case["supported"]
        })).expect("provider")];
        fixture.client.store().set_config(
            &child.key.environment,
            child.binding.generation(),
            config,
        );
        let modes = child
            .side_chat_modes(&fixture.client)
            .expect("compatible choices");
        assert_eq!(json!([modes.selected, modes.options]), expected[index]);
    }
}

fn spawn_stop(
    fixture: &mut Fixture,
    stop: LineageStop,
) -> oneshot::Receiver<Result<(), ClientError>> {
    let runtime = fixture.client.clone();
    let parent = fixture.parent.clone();
    let (sender, result) = oneshot::channel();
    fixture
        .pool
        .spawner()
        .spawn_local(async move {
            let _ = sender.send(
                parent
                    .stop_lineage(&runtime, || Some(key("host")), &stop)
                    .await,
            );
        })
        .expect("spawn stop");
    fixture.pool.run_until_stalled();
    result
}

#[test]
fn accepted_parent_stop_succeeds_if_child_run_already_ended() {
    let mut fixture = Fixture::new();
    fixture.edit_shell(|s| s.threads[5].active_run_id = Some(RunId("child-run".into())));
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("stop");
    let ack = fixture.server.defer_reply(WRITE);
    let result = spawn_stop(&mut fixture, stop);
    // The server ended the child run before the parent-stop acknowledgement arrived.
    fixture.edit_shell(|s| s.threads[5].active_run_id = None);
    ack.send(Ok(json!({"sequence":5}))).expect("ack");
    let result = fixture.finish(result);
    result.expect("accepted stop");
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn side_chat_refuses_an_overlong_prompt_with_the_composer_wording() {
    let mut fixture = Fixture::new();
    fixture
        .pool
        .run_until(fixture.client.composer_drafts().load())
        .expect("drafts");
    let child = fixture
        .parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("child");
    for (length, excess) in [(120_001, "1 character"), (121_000, "1,000 characters")] {
        let result = fixture.parent.prepare_side_message(
            &fixture.client,
            Some(&key("host")),
            child.clone(),
            "x".repeat(length),
        );
        match result {
            Err(ClientError::Rejected { message, .. }) => assert_eq!(
                message,
                format!(
                    "Prompt is {excess} over the 120,000-character limit. Shorten or split it before sending."
                )
            ),
            Err(other) => panic!("unexpected error: {other}"),
            Ok(_) => panic!("over-limit prompt was prepared"),
        }
    }
    assert!(fixture.server.calls(WRITE).is_empty());
}

#[test]
fn app_agent_without_a_run_can_stop_the_child_thread_on_new_servers() {
    let mut fixture = Fixture::new();
    let snapshot = fixture.client.store().snapshot();
    let mut config = snapshot.environments[&fixture.parent.key.environment]
        .config
        .as_deref()
        .expect("config")
        .clone();
    config.environment.capabilities.thread_stop = Some(true);
    fixture.client.store().set_config(
        &fixture.parent.key.environment,
        fixture.parent.binding.generation(),
        config,
    );
    put_agent(&fixture, |agent| agent["runId"] = Value::Null);
    let stop = lineage_stop_for(&fixture).expect("Stop shown without either run");
    fixture
        .pool
        .run_until(
            fixture
                .parent
                .stop_lineage(&fixture.client, || Some(key("host")), &stop),
        )
        .expect("stop");
    let calls = fixture.server.calls(WRITE);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], "thread.stop");
    assert_eq!(calls[0]["threadId"], "agent");
}

#[test]
fn a_mode_pick_changes_only_the_child_draft() {
    let mut fixture = Fixture::new();
    let drafts = fixture.client.composer_drafts();
    fixture.pool.run_until(drafts.load()).expect("drafts");
    let child = fixture
        .parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("child");
    fixture
        .parent
        .set_side_chat_mode(
            &fixture.client,
            Some(&key("host")),
            &child,
            RuntimeMode::ApprovalRequired,
        )
        .expect("mode");
    let doc = drafts.document().borrow().clone();
    let parent_key = drafts.thread_draft_key(&key("host"));
    let child_key = drafts.thread_draft_key(&key("child"));
    assert!(doc["draftsByThreadKey"][&parent_key]["runtimeMode"].is_null());
    assert_eq!(
        doc["draftsByThreadKey"][&child_key]["runtimeMode"],
        "approval-required"
    );
    assert!(
        doc["draftsByThreadKey"][&drafts.thread_draft_key(&key("fork"))]["runtimeMode"].is_null()
    );
}

#[test]
fn selection_change_during_stop_blocks_second_write() {
    let mut fixture = Fixture::new();
    fixture.edit_shell(|s| s.threads[5].active_run_id = Some(RunId("child-run".into())));
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("stop");
    let ack = fixture.server.defer_reply(WRITE);
    let selected = Rc::new(RefCell::new(Some(key("host"))));
    let sel = selected.clone();
    let runtime = fixture.client.clone();
    let parent = fixture.parent.clone();
    let (sender, result) = oneshot::channel();
    fixture
        .pool
        .spawner()
        .spawn_local(async move {
            let _ = sender.send(
                parent
                    .stop_lineage(&runtime, move || sel.borrow().clone(), &stop)
                    .await,
            );
        })
        .expect("spawn");
    fixture.pool.run_until_stalled();
    *selected.borrow_mut() = Some(key("other"));
    ack.send(Ok(json!({"sequence":5}))).expect("ack");
    let r = fixture.finish(result);
    assert!(matches!(r, Err(ClientError::SessionChanged)));
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn a_refused_parent_stop_without_child_work_is_an_error() {
    let mut fixture = Fixture::new();
    fixture.server.reply(
        "orchestration.getThreadProjection",
        Ok(crate::testing::environment::projection(
            "agent",
            "Agent",
            json!([]),
            json!([]),
        )),
    );
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("stop");
    fixture.server.reply(WRITE, Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"unsupported","commandId":"c","commandType":"subagent.stop"})));
    let r = fixture.pool.run_until(fixture.parent.stop_lineage(
        &fixture.client,
        || Some(key("host")),
        &stop,
    ));
    assert!(
        matches!(r, Err(ClientError::Rejected { ref message, .. }) if message == "unsupported")
    );
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn a_workflow_stop_with_an_invalid_ack_is_delivery_unknown() {
    let mut fixture = Fixture::new();
    put_agent(&fixture, |a| {
        a["origin"] = json!("provider_native");
        a["driver"] = json!("claudeAgent");
        a["workflow"] = json!({"name":"W","phases":[],"agents":[]});
    });
    let stop = lineage_stop_for(&fixture).expect("workflow stop");
    assert!(stop.is_workflow());
    fixture
        .server
        .reply("orchestration.stopWorkflow", Ok(json!({"sequence":"lost"})));
    let r = fixture.pool.run_until(fixture.parent.stop_lineage(
        &fixture.client,
        || Some(key("host")),
        &stop,
    ));
    assert!(matches!(r, Err(ClientError::DeliveryUnknown)));
    assert_eq!(fixture.server.calls("orchestration.stopWorkflow").len(), 1);
}

#[test]
fn a_read_only_parent_cannot_stage_side_chat_permissions() {
    let mut fixture = Fixture::new();
    fixture
        .pool
        .run_until(fixture.client.composer_drafts().load())
        .expect("drafts");
    fixture.server.set_permissions(&["orchestration:read"]);
    fixture
        .pool
        .run_until(fixture.client.reconnect(&fixture.parent.key.environment))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    let parent = BoundThread::capture(&fixture.client, key("host")).expect("parent");
    let child = parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("child");
    assert!(matches!(
        parent.set_side_chat_mode(
            &fixture.client,
            Some(&key("host")),
            &child,
            RuntimeMode::ApprovalRequired
        ),
        Err(ClientError::SessionChanged)
    ));
    let drafts = fixture.client.composer_drafts();
    let key = drafts.thread_draft_key(&child.key);
    assert!(drafts.document().borrow()["draftsByThreadKey"][&key]["runtimeMode"].is_null());
}

#[test]
fn a_live_projection_cannot_prepare_a_message_for_a_stale_chat() {
    let mut fixture = Fixture::new();
    fixture
        .pool
        .run_until(fixture.client.composer_drafts().load())
        .expect("drafts");
    let child = fixture
        .parent
        .side_chat(&fixture.client, &key("child").thread)
        .expect("child");
    fixture.edit_shell(|shell| {
        shell.threads[1].lineage.parent_thread_id = Some(ThreadId("other".into()))
    });
    assert!(child.projection(&fixture.client).is_some());
    assert!(matches!(
        fixture.parent.set_side_chat_mode(
            &fixture.client,
            Some(&key("host")),
            &child,
            RuntimeMode::ApprovalRequired
        ),
        Err(ClientError::SessionChanged)
    ));
    assert!(matches!(
        fixture.parent.prepare_side_message(
            &fixture.client,
            Some(&key("host")),
            child,
            "draft".into()
        ),
        Err(ClientError::SessionChanged)
    ));
}

#[test]
fn side_chat_enforces_project_and_provider_send_policy_before_dispatch() {
    let successful_project = "project";
    for (instance, project_disabled, policy, expected) in [
        (
            "codex",
            true,
            Value::Null,
            "Model turned off for this project. Turn it back on from web or desktop, or choose another model.",
        ),
        (
            "codex",
            false,
            json!({"organization":"Acme","lockedSettings":[],"limits":{"providers":{"allowedDrivers":["claudeAgent"]}}}),
            "Acme's policy does not allow this provider. Choose another model.",
        ),
        (
            "antigravity",
            false,
            Value::Null,
            "Antigravity model unavailable. Set up Antigravity on web or desktop, or choose another model.",
        ),
    ] {
        let mut fixture = Fixture::new();
        fixture
            .pool
            .run_until(fixture.client.composer_drafts().load())
            .expect("drafts");
        let child = fixture
            .parent
            .side_chat(&fixture.client, &key("child").thread)
            .expect("child");
        fixture
            .client
            .store()
            .update_thread(&child.key, child.binding.generation(), |state| {
                let projection = Rc::make_mut(state.projection.as_mut().expect("projection"));
                projection.thread.project_id = IdOrIndex::Id(
                    t3_contracts::base_schemas::ProjectId(successful_project.into()),
                );
                projection.thread.model_selection =
                    serde_json::from_value(json!({"instanceId":instance,"model":"gpt-5.4"}))
                        .expect("selection");
                true
            });
        let snapshot = fixture.client.store().snapshot();
        let mut config = serde_json::to_value(
            snapshot.environments[&child.key.environment]
                .config
                .as_deref()
                .expect("config"),
        )
        .expect("settings");
        config["settings"]["providerInstances"][instance] =
            json!({"driver":instance,"enabled":true});
        if project_disabled {
            config["settings"]["projectSettingsOverrides"][successful_project] =
                json!({"providerInstances":{"codex":{"enabled":false}}});
        }
        if !policy.is_null() {
            config["managedPolicy"] = policy;
        }
        config["providers"] = json!([{
            "instanceId":instance,"driver":instance,"enabled":true,"installed":instance != "antigravity",
            "version":null,"status":"ready","auth":{"status":"authenticated"},"checkedAt":"",
            "models":[{"slug":"gpt-5.4","name":"GPT 5.4","isCustom":false,"capabilities":null}],
            "slashCommands":[],"skills":[]
        }]);
        fixture.client.store().set_config(
            &child.key.environment,
            child.binding.generation(),
            serde_json::from_value(config).expect("config"),
        );
        let prepared = fixture.parent.prepare_side_message(
            &fixture.client,
            Some(&key("host")),
            child,
            "draft".into(),
        );
        assert!(
            matches!(prepared, Err(error) if error.to_string() == expected),
            "{instance} {project_disabled}"
        );
        assert!(fixture.server.calls(WRITE).is_empty());
    }
}

#[test]
fn a_legacy_child_with_no_shell_run_uses_the_projection_after_the_parent_stop() {
    let mut fixture = Fixture::new();
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("app-owned stop");
    let first = fixture.server.defer_reply(WRITE);
    let result = spawn_stop(&mut fixture, stop);
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
    assert!(
        fixture
            .server
            .calls("orchestration.getThreadProjection")
            .is_empty()
    );
    let mut child = crate::testing::environment::projection("agent", "Agent", json!([]), json!([]));
    let sample = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/samples/OrchestrationV2Run.jsonl"
    ));
    let mut run: Value = serde_json::from_str(sample.lines().next().expect("sample")).expect("run");
    run["id"] = json!("projection-run");
    run["threadId"] = json!("agent");
    run["status"] = json!("running");
    child["runs"] = json!([run]);
    fixture
        .server
        .reply("orchestration.getThreadProjection", Ok(child));
    first
        .send(Ok(json!({"sequence": 10})))
        .expect("acknowledge parent stop");
    fixture.finish(result).expect("stopped child");
    let reads = fixture.server.calls("orchestration.getThreadProjection");
    assert_eq!(reads, vec![json!({"threadId":"agent"})]);
    let calls = fixture.server.calls(WRITE);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["type"], "run.interrupt");
    assert_eq!(calls[1]["runId"], "projection-run");
    assert_eq!(calls[1]["holdQueue"], true);
}

#[test]
fn a_legacy_stop_rejects_a_projection_for_another_thread() {
    let mut fixture = Fixture::new();
    put_agent(&fixture, |agent| agent["runId"] = Value::Null);
    let stop = lineage_stop_for(&fixture).expect("app-owned stop");
    fixture.server.reply(
        "orchestration.getThreadProjection",
        Ok(crate::testing::environment::projection(
            "other",
            "Other",
            json!([]),
            json!([]),
        )),
    );
    let result = fixture.pool.run_until(fixture.parent.stop_lineage(
        &fixture.client,
        || Some(key("host")),
        &stop,
    ));
    assert!(matches!(result, Err(ClientError::SessionChanged)));
    assert!(fixture.server.calls(WRITE).is_empty());
}

#[test]
fn a_newer_queued_child_run_is_not_stopped_after_the_parent_acknowledgement() {
    let mut fixture = Fixture::new();
    let snapshot = fixture.client.store().snapshot();
    let mut config = snapshot.environments[&fixture.parent.key.environment]
        .config
        .as_deref()
        .expect("config")
        .clone();
    config.environment.capabilities.thread_stop = Some(true);
    fixture.client.store().set_config(
        &fixture.parent.key.environment,
        fixture.parent.binding.generation(),
        config,
    );
    fixture.edit_shell(|shell| shell.threads[5].latest_run_id = Some(RunId("older-run".into())));
    put_agent(&fixture, |_| {});
    let stop = lineage_stop_for(&fixture).expect("app-owned stop");
    let first = fixture.server.defer_reply(WRITE);
    let result = spawn_stop(&mut fixture, stop);
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
    fixture.edit_shell(|shell| {
        shell.threads[5].latest_run_id = Some(RunId("later-queued-run".into()));
        shell.threads[5].status = OrchestrationV2ShellThreadStatus::Queued;
    });
    first
        .send(Ok(json!({"sequence": 10})))
        .expect("accept parent stop");
    assert!(matches!(
        fixture.finish(result),
        Err(ClientError::SessionChanged)
    ));
    assert_eq!(fixture.server.calls(WRITE).len(), 1);
}

#[test]
fn prompt_revisions_distinguish_edits_from_attachment_changes() {
    let mut fixture = Fixture::new();
    let service = fixture.client.composer_drafts();
    fixture.pool.run_until(service.load()).expect("drafts");
    let id = service.thread_draft_key(&key("child"));
    let before = service.view_key(&id);
    let prompt_before = service.prompt_revision(&id);
    service
        .update(|document| {
            crate::thread_views::composer::web_content::add_images(
                document,
                &id,
                &[json!({"id":"image","type":"image","name":"image.png","mimeType":"image/png","sizeBytes":68,"previewUrl":""})],
                false,
            );
            Ok(())
        })
        .expect("attachment edit");
    let with_attachment = service.view_key(&id);
    assert_ne!(with_attachment.revision, before.revision);
    assert_eq!(service.prompt_revision(&id), prompt_before);
    service
        .set_prompt_key(&id, "temporary".into(), 9)
        .expect("edit");
    service
        .set_prompt_key(&id, String::new(), 0)
        .expect("clear");
    let after_typing = service.prompt_revision(&id);
    assert_eq!(after_typing, prompt_before + 2);
    for prompt in ["external edit", ""] {
        service
            .update(|document| {
                web_models::set_prompt(document, &id, prompt);
                Ok(())
            })
            .expect("document edit");
    }
    assert_eq!(service.prompt_revision(&id), after_typing + 2);
}

#[test]
fn child_unwatch_batch_ignores_new_runs_but_checks_the_selection_before_each_write() {
    for navigate in [false, true] {
        let mut fixture = Fixture::new();
        put_agent(&fixture, |agent| agent["runId"] = Value::Null);
        let stop = lineage_stop_for(&fixture).expect("app-owned stop");
        let mut child =
            crate::testing::environment::projection("agent", "Agent", json!([]), json!([]));
        child["thread"]["pullRequests"] = json!([7, 8].map(|number| {
            json!({
                "host":"github.com", "repository":"t3/test", "number":number,
                "url":format!("https://github.com/t3/test/pull/{number}"), "source":"manual",
                "linkedAt":"2026-01-01T00:00:00Z", "snapshot":null, "stack":null,
                "watch":{"startedAt":"2026-01-01T00:00:00Z","headSha":null,
                    "failedChecks":[],"passed":false,"remarksThrough":"2026-01-01T00:00:00Z",
                    "remarkIds":[],"conflicting":false,"wakes":0}
            })
        }));
        let projection: OrchestrationV2ThreadProjection =
            serde_json::from_value(child.clone()).expect("two watched PRs on the child projection");
        assert_eq!(
            projection
                .thread
                .pull_requests
                .flatten()
                .expect("watched links")
                .len(),
            2
        );
        fixture
            .server
            .reply("orchestration.getThreadProjection", Ok(child));
        let ack = fixture.server.defer_reply(WRITE);
        let selected = Rc::new(RefCell::new(key("host")));
        let current = selected.clone();
        let parent = fixture.parent.clone();
        let runtime = fixture.client.clone();
        let (sender, mut result) = oneshot::channel();
        fixture
            .pool
            .spawner()
            .spawn_local(async move {
                let _ = sender.send(
                    parent
                        .stop_lineage(&runtime, || Some(current.borrow().clone()), &stop)
                        .await,
                );
            })
            .expect("spawn stop");
        fixture.pool.run_until_stalled();
        let writes = fixture.server.calls(WRITE);
        assert_eq!(
            writes.len(),
            1,
            "unwatch did not start: {:?}",
            result.try_recv()
        );
        assert_eq!(writes[0]["type"], "thread.pull-request.watch");
        assert_eq!(writes[0]["threadId"], "agent");
        assert_eq!(writes[0]["number"], 7);
        assert_eq!(writes[0]["watching"], false);
        if navigate {
            *selected.borrow_mut() = key("other");
        } else {
            fixture.edit_shell(|shell| {
                let child = &mut shell.threads[5];
                child.active_run_id = Some(RunId("new-run".into()));
                child.latest_run_id = child.active_run_id.clone();
            });
        }
        ack.send(Ok(json!({"sequence":7})))
            .expect("acknowledge the first unwatch");
        let result = fixture.finish(result);
        let writes = fixture.server.calls(WRITE);
        if navigate {
            assert!(matches!(result, Err(ClientError::SessionChanged)));
            assert_eq!(writes.len(), 1);
        } else {
            result.expect("a new run cannot invalidate the remaining unwatch");
            assert_eq!(writes.len(), 2);
            assert_eq!(writes[1]["type"], "thread.pull-request.watch");
            assert_eq!(writes[1]["threadId"], "agent");
            assert_eq!(writes[1]["number"], 8);
            assert_eq!(writes[1]["watching"], false);
        }
    }
}

#[test]
fn lane_38_card_metadata_comes_from_the_selected_agent_record_and_session() {
    let mut fixture = Fixture::new();
    put_agent(&fixture, |agent| {
        agent["model"] = json!("older-model");
    });
    fixture.client.store().update_thread(
        &fixture.parent.key,
        fixture.parent.binding.generation(),
        |state| {
            let agents = &mut Rc::make_mut(state.projection.as_mut().expect("live")).subagents;
            let mut newer = agents[0].clone();
            newer.id = IdOrIndex::Id(NodeId("newer-task".into()));
            newer.provider_instance_id = IdOrIndex::Id(
                t3_contracts::provider_instance::ProviderInstanceId("claude-review".into()),
            );
            newer.model = Some("newer-model".into());
            agents.push(newer);
            true
        },
    );
    let lineage = fixture.parent.lineage(&fixture.client);
    let id = lineage
        .rows
        .iter()
        .find(|row| row.target == key("agent"))
        .and_then(|row| row.agent.as_ref())
        .expect("matched projected task");
    let record = fixture
        .parent
        .lineage_agent(&fixture.client, id)
        .expect("card data");
    assert_eq!(record.model.as_deref(), Some("newer-model"));
    assert_eq!(
        crate::thread_views::timeline_events::resolved_id(&record.provider_instance_id),
        Some("claude-review"),
    );
    assert!(
        fixture
            .parent
            .lineage_agent(&fixture.client, &NodeId("missing".into()))
            .is_none()
    );
    fixture.client.store().update_thread(
        &fixture.parent.key,
        fixture.parent.binding.generation(),
        |state| {
            state.status = SyncStatus::Cached;
            true
        },
    );
    assert!(fixture.parent.lineage_agent(&fixture.client, id).is_none());
    fixture
        .pool
        .run_until(fixture.client.reconnect(&fixture.parent.key.environment))
        .expect("replacement session");
    assert!(fixture.parent.lineage_agent(&fixture.client, id).is_none());
}
