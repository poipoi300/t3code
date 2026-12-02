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
    assert!(matches!(
        f.pool.run_until(recv).expect("result"),
        Err(ClientError::DeliveryUnknown)
    ));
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
fn leaving_during_a_fork_does_not_send_the_prompt_or_delete_the_child() {
    let mut f = Fixture::new();
    let selected = Rc::new(RefCell::new(Some(f.parent.key.clone())));
    let active = selected.clone();
    let parent = f.parent.clone();
    let client = f.client.clone();
    let (done, result) = oneshot::channel();
    let reply = f.server.defer_reply(WRITE);
    f.pool
        .spawner()
        .spawn_local(async move {
            let outcome = parent
                .start_side_chat(&client, || active.borrow().clone(), "unsubmitted")
                .await;
            done.send(outcome).expect("receiver");
        })
        .expect("spawn");
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(WRITE).len(), 1);
    *selected.borrow_mut() = Some(key("other"));
    reply.send(Ok(json!({"sequence":1}))).expect("pending fork");
    f.pool.run_until_stalled();
    assert!(matches!(
        result.now_or_never(),
        Some(Ok(Err(ClientError::SessionChanged)))
    ));
    assert_eq!(f.server.calls(WRITE).len(), 1);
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
    assert!(matches!(
        f.pool.run_until(result),
        Ok(Err(ClientError::SessionChanged))
    ));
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
        let outcome = f.pool.run_until(result).expect("result");
        let calls = f.server.calls(WRITE);
        if uncertain {
            assert!(matches!(outcome, Err(ClientError::DeliveryUnknown)));
            assert_eq!(calls.len(), 2);
        } else {
            assert!(matches!(outcome, Err(ClientError::Rejected { .. })));
            assert_eq!(calls.len(), 3);
            assert_eq!(calls[2]["threadId"], target.0);
            assert_eq!(calls[2]["type"], "thread.delete");
            assert_eq!(calls[2]["onlyIfUnused"], true);
        }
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
        assert!(matches!(
            f.pool.run_until(result),
            Ok(Err(ClientError::SessionChanged))
        ));
        assert_eq!(f.server.calls(WRITE).len(), 2);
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
