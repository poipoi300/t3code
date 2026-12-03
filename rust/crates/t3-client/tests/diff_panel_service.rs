#![allow(clippy::unwrap_used)]
//! The diff panel's client service against the fake server: DiffPanel.tsx's turn diff, its
//! typed failure, test-file hiding, folds, and review comments into the composer draft.

mod support {
    pub mod fake_server;
}
use futures::{
    FutureExt, StreamExt,
    channel::{mpsc, oneshot},
    stream::LocalBoxStream,
};
use serde_json::json;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use support::fake_server::*;
use t3_client::{
    ClientStore,
    composition::ClientRuntime,
    connection::PairingInput,
    permissions::SessionGrants,
    persistence::Record,
    platform::{Storage, StorageArea, StorageKey, StorageWrite},
    types::ThreadKey,
    view_logic::shell::diff_state::{STORAGE_KEY, Selection},
    workspace::diff_panel::{
        DiffPanelSnapshot, FilePatchStatus,
        comments::Side,
        logic::{DiffBody, DiffLabel},
    },
};
use t3_contracts::{base_schemas::RunId, orchestration_v2::OrchestrationV2CreationSource};

const PATCH: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -10,3 +10,3 @@\n keep\n-old\n+new\n tail\ndiff --git a/src/a.test.ts b/src/a.test.ts\n--- a/src/a.test.ts\n+++ b/src/a.test.ts\n@@ -1 +1 @@\n-x\n+y\n";

fn key() -> ThreadKey {
    ThreadKey {
        environment: environment("env"),
        thread: thread("t1"),
    }
}

fn checkpoint(id: &str, run: &str, ordinal: u64) -> serde_json::Value {
    json!({"id":id,"threadId":"t1","scopeId":"scope","runId":run,"nodeId":"node",
        "parentCheckpointId":null,"ordinalWithinScope":ordinal,"appRunOrdinal":ordinal,
        "ref":format!("refs/t3/{id}"),"status":"ready","files":[],"capturedAt":NOW})
}

fn script(h: &Harness, tag: &str, result: Result<serde_json::Value, serde_json::Value>) {
    h.server()
        .state
        .borrow_mut()
        .rpc_script
        .entry(tag.into())
        .or_default()
        .push_back(result);
}

fn snapshot_with_checkpoints() -> serde_json::Value {
    let mut snapshot = thread_snapshot("t1");
    snapshot["projection"]["checkpoints"] =
        json!([checkpoint("c1", "r1", 1), checkpoint("c2", "r2", 2)]);
    snapshot
}

fn paired(h: &mut Harness) -> ClientRuntime<TestPlatform> {
    pair_with_snapshot(h, snapshot_with_checkpoints())
}

fn pair_with_snapshot(h: &mut Harness, snapshot: serde_json::Value) -> ClientRuntime<TestPlatform> {
    h.server()
        .state
        .borrow_mut()
        .thread_snapshots
        .insert("t1".into(), snapshot);
    let c = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(c.pair(PairingInput {
        pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
        ..Default::default()
    }))
    .unwrap();
    c.open_thread(&key());
    h.settle();
    c
}

/// The next snapshot that satisfies `done`, settling the harness between answers.
fn until(
    h: &mut Harness,
    mut stream: LocalBoxStream<'static, Rc<DiffPanelSnapshot>>,
    done: impl Fn(&DiffPanelSnapshot) -> bool + 'static,
) -> (
    Rc<DiffPanelSnapshot>,
    LocalBoxStream<'static, Rc<DiffPanelSnapshot>>,
) {
    h.settle();
    h.run(async move {
        loop {
            let next = stream.next().await.expect("the watch keeps answering");
            if done(&next) {
                return (next, stream);
            }
        }
    })
}

#[test]
fn a_turn_reads_its_turn_diff_and_lists_its_files_and_totals() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });
    assert_eq!(snapshot.resolved.scope_label, DiffLabel::LatestTurn);
    assert_eq!(snapshot.turns.len(), 2);
    let paths: Vec<_> = snapshot
        .shown_files
        .iter()
        .map(|(_, p)| p.as_str())
        .collect();
    assert_eq!(paths, vec!["src/a.ts", "src/a.test.ts"]);
    let stat = snapshot.view.stat.unwrap();
    assert_eq!((stat.additions, stat.deletions), (2, 2));
    assert_eq!(snapshot.test_file_count, 1);
    let calls = h.server().state.borrow().rpc_calls.clone();
    let call = calls
        .iter()
        .find(|(tag, _)| tag == "orchestration.getTurnDiff")
        .expect("the turn diff was read");
    assert_eq!(call.1["fromTurnCount"], 1);
    assert_eq!(call.1["toTurnCount"], 2);
}

#[test]
fn the_first_turn_reads_the_full_thread_diff_and_shows_its_typed_failure() {
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push(("orchestration.getFullThreadDiff", t3_rpc::CallKind::Unary));
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getFullThreadDiff",
        Err(
            json!({"_tag":"OrchestrationGetFullThreadDiffError","message":"Checkpoint is missing."}),
        ),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r1".into()), None))
        .unwrap();
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| s.view.error.is_some());
    assert_eq!(snapshot.resolved.scope_label, DiffLabel::Turn(Some(1)));
    assert_eq!(
        snapshot.view.body,
        DiffBody::Empty {
            no_net_changes: false
        }
    );
    let calls = h.server().state.borrow().rpc_calls.clone();
    assert!(
        calls
            .iter()
            .any(|(tag, input)| tag == "orchestration.getFullThreadDiff"
                && input["toTurnCount"] == 1),
        "error {:?}, calls {:?}",
        snapshot.view.error,
        calls.iter().map(|(tag, _)| tag.clone()).collect::<Vec<_>>()
    );
}

#[test]
fn checkpoint_diff_requests_send_false_when_showing_whitespace() {
    let mut h = Harness::new("env");
    let full = "orchestration.getFullThreadDiff";
    let turn = "orchestration.getTurnDiff";
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push((full, t3_rpc::CallKind::Unary));
    let c = paired(&mut h);
    let service = c.diff_panel();
    service.set_ignore_whitespace(false);

    script(
        &h,
        full,
        Ok(json!({"fromTurnCount":0,"toTurnCount":1,"threadId":"t1","diff":PATCH})),
    );
    script(
        &h,
        turn,
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    h.run(service.select_turn(&key(), RunId("r1".into()), None))
        .unwrap();
    let (_, watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (_, _watch) = until(&mut h, watch, |s| {
        s.resolved.section_id == "turn:r2" && s.shown_patch.is_some()
    });
    let state = h.server().state.borrow();
    for method in [full, turn] {
        let (_, input) = state
            .rpc_calls
            .iter()
            .find(|(tag, _)| tag == method)
            .unwrap();
        assert_eq!(
            input.get("ignoreWhitespace"),
            Some(&json!(false)),
            "{method} payload: {input}"
        );
    }
}

#[test]
fn hiding_test_files_folds_and_review_comments_follow_the_client_state() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });

    h.run(service.set_hide_test_files(true)).unwrap();
    let (hidden, watch) = until(&mut h, watch, |s| s.hide_test_files);
    let paths: Vec<_> = hidden.shown_files.iter().map(|(_, p)| p.clone()).collect();
    assert_eq!(paths, vec!["src/a.ts".to_owned()]);
    assert!(!hidden.shown_patch.as_deref().unwrap().contains("a.test.ts"));

    // `diffFilesCollapsed` defaults to true: every file starts folded.
    let first = snapshot.shown_files[0].0.clone();
    assert!(hidden.collapsed.contains(&first));
    service.toggle_file(&hidden, &first);
    let unfolded_key = first.clone();
    let (unfolded, watch) = until(&mut h, watch, move |s| !s.collapsed.contains(&unfolded_key));
    // One shown file is open, so "Collapse all files" folds every shown file.
    service.toggle_all_files(&unfolded);
    let folded_key = first.clone();
    let (folded, watch) = until(&mut h, watch, move |s| s.collapsed.contains(&folded_key));
    assert!(folded.collapsed.contains(&first));

    // The new side's second excerpt line is src/a.ts line 11, the added line.
    service
        .add_review_comment(&key(), &folded, Side::New, (1, 1), "Why this?")
        .unwrap();
    let (commented, watch) = until(&mut h, watch, |s| !s.annotations.is_empty());
    let annotation = &commented.annotations[0];
    assert_eq!(annotation.text, "Why this?");
    assert_eq!(annotation.range_label, "+11");
    assert_eq!((annotation.side, annotation.line), (Side::New, 1));
    let id = annotation.id.clone();
    service.remove_review_comment(&key(), &id).unwrap();
    let (cleared, _watch) = until(&mut h, watch, |s| s.annotations.is_empty());
    assert!(cleared.annotations.is_empty());
}

#[test]
fn review_comments_stay_in_the_diff_and_resolve_in_the_open_answer() {
    use t3_client::thread_views::composer::target::ComposerTarget;
    use t3_contracts::base_schemas::RuntimeRequestId;

    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });
    service
        .add_review_comment(&key(), &snapshot, Side::New, (0, 0), "An earlier note")
        .unwrap();
    let (_, watch) = until(&mut h, watch, |s| s.annotations.len() == 1);

    let store = c.store();
    let generation = store.snapshot().environments[&key().environment].session;
    store.update_thread(&key(), generation, |thread| {
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests.push(
            serde_json::from_value(json!({"id":"request","nodeId":"node","providerTurnId":null,
                "nativeRequestRef":null,"kind":"user_input","status":"pending",
                "responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":NOW,"resolvedAt":null}))
            .unwrap(),
        );
        projection.turn_items.push(
            serde_json::from_value(json!({"type":"user_input_request","id":"input-item",
            "threadId":"t1","runId":null,"nodeId":"node","providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,
            "status":"running","title":null,"startedAt":null,"completedAt":null,
            "updatedAt":NOW,"requestId":"request","questions":[
                {"id":"scope","header":"Scope","question":"Which scope?","options":[]}
            ]}))
            .unwrap(),
        );
        true
    });
    let questions = c.pending_user_input(&key());
    let question_draft = questions.view().unwrap().question_draft_key.clone();
    let drafts = c.composer_drafts();
    let normal = drafts.thread_draft_key(&key());
    let normal_prompt = drafts.view_key(&normal).prompt.clone();
    service
        .add_review_comment(
            &key(),
            &snapshot,
            Side::New,
            (1, 1),
            "A note for the answer",
        )
        .unwrap();
    let document = drafts.document();
    assert_eq!(
        document.borrow()["draftsByThreadKey"][&normal]["reviewComments"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(drafts.view_key(&normal).prompt, normal_prompt);
    let answer_prompt = drafts.view_key(&question_draft).prompt.clone();
    let chips = c
        .composer_chips(ComposerTarget::Draft {
            draft_id: question_draft.clone(),
            environment_id: Some(key().environment),
        })
        .answering(key())
        .snapshot()
        .unwrap();
    assert_eq!(chips.records.len(), 2);
    assert!(chips.records.keys().any(|id| answer_prompt.contains(id)));

    let (commented, watch) = until(&mut h, watch, |s| s.annotations.len() == 2);
    let added = commented
        .annotations
        .iter()
        .find(|annotation| annotation.text == "A note for the answer")
        .unwrap();
    service.remove_review_comment(&key(), &added.id).unwrap();
    assert!(drafts.view_key(&question_draft).prompt.trim().is_empty());
    let (cleared, _) = until(&mut h, watch, |s| s.annotations.len() == 1);
    assert_eq!(cleared.annotations[0].text, "An earlier note");

    service
        .add_review_comment(
            &key(),
            &snapshot,
            Side::New,
            (1, 1),
            "A note for the answer",
        )
        .unwrap();
    script(
        &h,
        "orchestration.dispatchCommand",
        Ok(json!({"sequence":2})),
    );
    questions
        .advance(&RuntimeRequestId("request".into()), "scope")
        .unwrap();
    h.settle();
    let server = h.server();
    let server = server.state.borrow();
    let (_, command) = server
        .rpc_calls
        .iter()
        .rev()
        .find(|(method, _)| method == "orchestration.dispatchCommand")
        .unwrap();
    let answer = command["answers"]["scope"].as_str().unwrap();
    assert!(answer.contains("A note for the answer"), "{answer}");
    assert!(!answer.contains("t3-context://"), "{answer}");
    drop(server);

    store.update_thread(&key(), generation, |thread| {
        Rc::make_mut(thread.projection.as_mut().unwrap())
            .runtime_requests
            .clear();
        true
    });
    assert!(questions.view().is_none());
    let document = document.borrow();
    assert_eq!(
        document["draftsByThreadKey"][&normal]["reviewComments"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

#[test]
fn a_comment_across_two_files_is_refused() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });
    assert!(
        service
            .draft_comment_label(&snapshot, Side::New, (2, 3))
            .is_none()
    );
    assert!(
        service
            .add_review_comment(&key(), &snapshot, Side::New, (2, 3), "x")
            .is_err()
    );
}

#[test]
fn an_unserved_diff_method_shows_its_unsupported_reason_not_an_empty_success() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r1".into()), None))
        .unwrap();
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| s.view.error.is_some());
    assert!(
        snapshot
            .view
            .error
            .as_deref()
            .unwrap()
            .contains("does not serve")
    );
    assert_eq!(
        snapshot.view.body,
        DiffBody::Empty {
            no_net_changes: false
        }
    );
}

#[test]
fn a_removed_turn_falls_back_to_the_latest_and_saves_the_replacement() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("removed".into()), Some("src/a.ts")))
        .unwrap();

    let (_, _watch) = until(&mut h, service.watch(key()), |s| {
        s.resolved.scope_label == DiffLabel::LatestTurn
    });
    assert_eq!(
        service.selection(&key()),
        Selection::Turn {
            turn_id: RunId("r2".into()),
            file_path: Some("src/a.ts".into()),
            reveal_request_id: 1,
        }
    );

    let restored = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    )
    .diff_panel();
    let (_, _watch) = until(&mut h, restored.watch(key()), |_| true);
    assert_eq!(restored.selection(&key()), service.selection(&key()));
}

#[test]
fn bounded_history_preserves_the_saved_selection_for_an_unloaded_turn() {
    let mut h = Harness::new("env");
    let mut bounded = snapshot_with_checkpoints();
    bounded["hasMoreHistory"] = json!(true);
    bounded["historyCursor"] = json!("older");
    let c = pair_with_snapshot(&mut h, bounded);
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("older".into()), Some("src/a.ts")))
        .unwrap();
    let (_, _watch) = until(&mut h, service.watch(key()), |s| s.turns.len() == 2);

    let selection = Selection::Turn {
        turn_id: RunId("older".into()),
        file_path: Some("src/a.ts".into()),
        reveal_request_id: 1,
    };
    assert_eq!(service.selection(&key()), selection);
    let restored = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    )
    .diff_panel();
    let (_, _watch) = until(&mut h, restored.watch(key()), |_| true);
    assert_eq!(restored.selection(&key()), selection);
}

const PREVIEW: &str = "review.getDiffPreview";
const REFS: &str = "vcs.listRefs";

fn repository(h: &mut Harness) -> ClientRuntime<TestPlatform> {
    h.server().state.borrow_mut().extra_methods.extend([
        (PREVIEW, t3_rpc::CallKind::Unary),
        (REFS, t3_rpc::CallKind::Unary),
    ]);
    let client = paired(h);
    grant_repository_reads(&client);
    client
}

fn grant_repository_reads(client: &ClientRuntime<TestPlatform>) {
    client
        .client(&key().environment)
        .unwrap()
        .session()
        .unwrap()
        .update_grants(SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into(), "filesystem:read".into()].into(),
        });
}

fn repo_preview(patch: &str) -> serde_json::Value {
    json!({"cwd":"/workspace/root","generatedAt":NOW,"sources":[{
        "id":"branch-range","kind":"branch-range","title":"Git diff","baseRef":"origin/main",
        "headRef":"feature","diff":patch,"diffHash":"hash","truncated":false
    }]})
}

fn wire_calls(h: &Harness, method: &str) -> Vec<serde_json::Value> {
    h.server()
        .state
        .borrow()
        .rpc_calls
        .iter()
        .filter(|(tag, _)| tag == method)
        .map(|(_, payload)| payload.clone())
        .collect()
}

fn ref_row(name: &str, remote: Option<&str>) -> serde_json::Value {
    json!({"name":name,"isRemote":remote.is_some(),"remoteName":remote,"current":name == "feature",
        "isDefault":name == "main","worktreePath":null})
}

fn ref_result(refs: Vec<serde_json::Value>) -> serde_json::Value {
    json!({"totalCount":refs.len(),"refs":refs,"isRepo":true,"hasPrimaryRemote":true,"nextCursor":null})
}

#[test]
fn comparison_refs_pair_origin_and_the_selected_base_survives_scope_and_reload() {
    let mut h = Harness::new("env");
    let client = repository(&mut h);
    let service = client.diff_panel();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (snapshot, mut watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    let target = snapshot.base_refs.clone().unwrap();

    script(
        &h,
        REFS,
        Ok(ref_result(vec![
            ref_row("feature", None),
            ref_row("main", None),
        ])),
    );
    script(
        &h,
        REFS,
        Ok(ref_result(vec![
            ref_row("team/main", Some("team")),
            ref_row("origin/main", Some("origin")),
            ref_row("origin/other", Some("origin")),
        ])),
    );
    let choices = h
        .run(service.base_refs(target.clone(), " MAIN ".into()))
        .unwrap();
    let calls = wire_calls(&h, REFS);
    assert_eq!(
        calls
            .iter()
            .map(|call| call["refKind"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["local", "remote"]
    );
    for call in &calls {
        assert_eq!(call["query"], "MAIN");
        assert_eq!(call["cwd"], "/workspace/root");
        assert_eq!(call["limit"], 100);
        assert_eq!(call["includeMatchingRemoteRefs"], true);
    }
    assert_eq!(choices.len(), 2);
    assert_eq!(choices[0].local.as_deref(), Some("main"));
    assert_eq!(choices[0].remote.as_deref(), Some("origin/main"));
    assert_eq!(choices[1].local, None);
    assert_eq!(choices[1].remote.as_deref(), Some("team/main"));

    let remote = choices[0].remote.as_deref().unwrap();
    h.run(service.select_comparison_base(&target, Some(remote)))
        .unwrap();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (_, next) = until(&mut h, watch, |s| {
        s.shown_patch.is_some() && s.resolved.base_ref.is_some()
    });
    watch = next;
    let calls = wire_calls(&h, PREVIEW);
    assert_eq!(calls.last().unwrap()["baseRef"], remote);
    let restored = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    )
    .diff_panel();
    let (_, _) = until(&mut h, restored.watch(key()), |_| true);
    assert_eq!(
        restored.selection(&key()),
        Selection::Branch {
            base_ref: Some(remote.into())
        }
    );
    h.run(service.select_scope(&key(), "unstaged")).unwrap();
    h.run(service.select_scope(&key(), "commit:123")).unwrap();
    assert_eq!(
        service.selection(&key()),
        Selection::Commit {
            sha: "123".into(),
            base_ref: Some(remote.into())
        }
    );
    h.run(service.select_scope(&key(), "branch")).unwrap();

    assert_eq!(
        service.selection(&key()),
        Selection::Branch {
            base_ref: Some(remote.into())
        }
    );
    h.run(service.select_comparison_base(&target, None))
        .unwrap();
    assert_eq!(
        service.selection(&key()),
        Selection::Branch { base_ref: None }
    );
    drop(watch);
}

#[test]
fn a_replaced_session_refuses_an_old_comparison_target() {
    let mut h = Harness::new("env");
    let client = repository(&mut h);
    let service = client.diff_panel();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    let target = snapshot.base_refs.clone().unwrap();
    let read = service.base_refs(target.clone(), String::new());

    h.server().hang_up();
    h.settle();
    h.advance(10_000);
    grant_repository_reads(&client);

    assert!(matches!(
        h.run(read),
        Err(t3_client::ClientError::Cancelled)
    ));
    assert!(matches!(
        h.run(service.select_comparison_base(&target, Some("other"))),
        Err(t3_client::ClientError::Cancelled)
    ));
    assert!(wire_calls(&h, REFS).is_empty());
    assert_eq!(service.selection(&key()), Selection::default());
}

#[test]
fn a_base_ref_read_in_flight_is_cancelled_when_the_scope_changes() {
    let mut h = Harness::new("env");
    let service = repository(&mut h).diff_panel();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    let (answer, deferred) = oneshot::channel();
    let deferred = RefCell::new(Some(deferred));
    let server = Rc::downgrade(&h.platform.server);
    script(&h, REFS, Ok(ref_result(vec![ref_row("main", None)])));
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != REFS || request.payload["refKind"] != "remote" {
            return None;
        }
        let deferred = deferred.borrow_mut().take().unwrap();
        server
            .upgrade()?
            .state
            .borrow_mut()
            .rpc_calls
            .push((request.tag.clone(), request.payload.clone()));
        Some(t3_rpc::HandlerOutput::Unary(
            async move { t3_rpc::Exit::success(deferred.await.unwrap()) }.boxed_local(),
        ))
    }));
    let read = service.base_refs(snapshot.base_refs.clone().unwrap(), String::new());
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    h.spawn(async move {
        output.replace(Some(read.await));
    });
    h.settle();
    assert_eq!(wire_calls(&h, REFS).len(), 2);
    assert!(result.borrow().is_none());

    h.run(service.select_scope(&key(), "unstaged")).unwrap();
    answer.send(ref_result(Vec::new())).unwrap();
    h.settle();
    assert!(matches!(
        result.borrow().as_ref(),
        Some(Err(t3_client::ClientError::Cancelled))
    ));
}

#[test]
fn a_finished_ref_reply_is_refused_if_its_endpoint_closes_before_the_read_resumes() {
    let mut h = Harness::new("env");
    let client = repository(&mut h);
    let service = client.diff_panel();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    for _ in 0..2 {
        script(&h, REFS, Ok(ref_result(Vec::new())));
    }
    let mut read = service.base_refs(snapshot.base_refs.clone().unwrap(), String::new());
    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
    assert!(read.as_mut().poll(&mut cx).is_pending());
    h.settle();
    assert_eq!(wire_calls(&h, REFS).len(), 2);

    h.server().hang_up();
    h.settle();
    h.advance(10_000);
    grant_repository_reads(&client);
    assert!(matches!(
        h.run(read),
        Err(t3_client::ClientError::Disconnected)
    ));
}

#[test]
fn a_remembered_base_restores_while_the_saved_scope_is_unstaged() {
    let mut h = Harness::new("env");
    let mut saved = t3_client::view_logic::shell::diff_state::DiffStore::default();
    saved.select_base(key(), Some("origin/release"));
    saved.select_git(key(), true);
    write_diff_store(&mut h, &saved);
    let service = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        h.spawner(),
    )
    .diff_panel();
    let (_, _watch) = until(&mut h, service.watch(key()), |_| true);
    assert_eq!(service.selection(&key()), Selection::Unstaged);
    h.run(service.select_scope(&key(), "branch")).unwrap();
    assert_eq!(
        service.selection(&key()),
        Selection::Branch {
            base_ref: Some("origin/release".into())
        }
    );
}

fn write_diff_store(h: &mut Harness, saved: &t3_client::view_logic::shell::diff_state::DiffStore) {
    let record = Record::new(
        "diff-panel-state",
        None,
        STORAGE_KEY,
        2,
        serde_json::from_str::<serde_json::Value>(&saved.encode().unwrap()).unwrap(),
    );
    let platform = h.platform.clone();
    h.run(async move {
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: StorageKey::new("diff-panel-state", None, STORAGE_KEY),
                    value: Some(serde_json::to_vec(&record).unwrap()),
                }],
            )
            .await
            .unwrap();
    });
}

#[test]
fn branch_commits_use_the_base_on_the_active_saved_selection() {
    const COMMITS: &str = "review.getBranchCommits";
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push((COMMITS, t3_rpc::CallKind::Unary));
    let mut saved = t3_client::view_logic::shell::diff_state::DiffStore::default();
    saved.select_base(key(), Some("old"));
    saved.by_thread.insert(
        key(),
        Selection::Branch {
            base_ref: Some("active".into()),
        },
    );
    write_diff_store(&mut h, &saved);
    let service = repository(&mut h).diff_panel();
    let (_, _watch) = until(&mut h, service.watch(key()), |_| true);
    script(&h, COMMITS, Ok(json!({"commits":[],"truncated":false})));
    let mut commits = service.branch_commits(&key());
    h.run(async move {
        loop {
            let next = commits.next().await.unwrap();
            if let Some(error) = next.error {
                panic!("{error}");
            }
            if next.commits.is_some() {
                break;
            }
        }
    });
    assert_eq!(wire_calls(&h, COMMITS)[0]["baseRef"], "active");
}

fn file_stat(path: &str, previous: Option<&str>) -> serde_json::Value {
    json!({"path":path,"previousPath":previous,"additions":1,"deletions":1})
}

fn repository_file_preview() -> serde_json::Value {
    let mut preview = repo_preview("");
    preview["sources"][0]["truncated"] = json!(true);
    preview["sources"][0]["files"] = json!([
        file_stat("a.rs", None),
        file_stat("b.rs", None),
        file_stat("c.rs", None),
        file_stat("d.rs", None),
        file_stat("e.rs", Some("old.rs")),
        file_stat("f.rs", None)
    ]);
    preview
}

fn file_patch(old: &str, new: &str, line: &str) -> serde_json::Value {
    let metadata = if old != new {
        format!("similarity index 80%\nrename from {old}\nrename to {new}\n")
    } else {
        String::new()
    };
    repo_preview(&format!(
        "diff --git a/{old} b/{new}\n{metadata}--- a/{old}\n+++ b/{new}\n@@ -1 +1 @@\n-before\n+{line}\n"
    ))
}

fn script_file_patches(
    h: &Harness,
    answers: impl IntoIterator<Item = (&'static str, serde_json::Value)>,
) {
    let answers = RefCell::new(answers.into_iter().collect::<BTreeMap<_, _>>());
    let server = Rc::downgrade(&h.platform.server);
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != PREVIEW {
            return None;
        }
        let path = request.payload["file"]["path"].as_str()?;
        let answer = answers.borrow_mut().remove(path)?;
        server
            .upgrade()?
            .state
            .borrow_mut()
            .rpc_calls
            .push((request.tag.clone(), request.payload.clone()));
        Some(t3_rpc::HandlerOutput::Unary(
            async move { t3_rpc::Exit::success(answer) }.boxed_local(),
        ))
    }));
}

#[test]
fn truncated_repository_previews_read_four_patches_then_load_demanded_files_and_retry_errors() {
    let mut h = Harness::new("env");
    let client = repository(&mut h);
    let service = client.diff_panel();
    script(&h, PREVIEW, Ok(repository_file_preview()));
    let mut truncated = file_patch("c.rs", "c.rs", "partial-file");
    let source = &mut truncated["sources"][0];
    source["truncated"] = json!(true);
    source["diff"] = json!(format!(
        "{}@@ -3 +3 @@\n-cut",
        source["diff"].as_str().unwrap()
    ));
    script_file_patches(
        &h,
        [
            ("a.rs", file_patch("a.rs", "a.rs", "first-file")),
            (
                "b.rs",
                json!({"cwd":"/workspace/root","generatedAt":NOW,"sources":[]}),
            ),
            ("c.rs", truncated),
            ("d.rs", file_patch("d.rs", "d.rs", "fourth-file")),
        ],
    );
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| {
        s.file_patches.as_ref().is_some_and(|files| {
            ["a.rs", "b.rs", "c.rs", "d.rs"].iter().all(|path| {
                matches!(
                    files.status(path),
                    Some(
                        FilePatchStatus::Ready
                            | FilePatchStatus::Truncated
                            | FilePatchStatus::Failed
                    )
                )
            })
        })
    });
    let files = snapshot.file_patches.as_ref().unwrap();
    assert_eq!(files.status("b.rs"), Some(FilePatchStatus::Failed));
    assert_eq!(files.status("c.rs"), Some(FilePatchStatus::Truncated));
    assert_eq!(files.status("e.rs"), Some(FilePatchStatus::Waiting));
    assert_eq!(files.status("f.rs"), Some(FilePatchStatus::Waiting));
    let patch = snapshot.shown_patch.as_deref().unwrap();
    assert!(patch.contains("+first-file") && patch.contains("+partial-file"));
    assert!(!patch.contains("-cut"));
    assert_eq!(snapshot.view.stat.unwrap().additions, 6);
    assert!(snapshot.view.banners.is_empty());
    assert_eq!(wire_calls(&h, PREVIEW).len(), 5);

    script(
        &h,
        PREVIEW,
        Ok(file_patch("old.rs", "e.rs", "revealed-file")),
    );
    files.request("e.rs");
    let (snapshot, watch) = until(&mut h, watch, |s| {
        s.shown_patch
            .as_deref()
            .is_some_and(|patch| patch.contains("+revealed-file"))
    });
    let calls = wire_calls(&h, PREVIEW);
    let request = &calls[5];
    assert_eq!(
        request["file"],
        json!({"path":"e.rs","previousPath":"old.rs","sourceKind":"branch-range"})
    );
    assert_eq!(request["cwd"], "/workspace/root");
    assert_eq!(request["baseRef"], "origin/main");

    script(&h, PREVIEW, Ok(file_patch("b.rs", "b.rs", "retry-worked")));
    snapshot.file_patches.as_ref().unwrap().retry("b.rs");
    let (snapshot, watch) = until(&mut h, watch, |s| {
        s.shown_patch
            .as_deref()
            .is_some_and(|patch| patch.contains("+retry-worked"))
    });
    assert_eq!(
        snapshot.file_patches.as_ref().unwrap().status("b.rs"),
        Some(FilePatchStatus::Ready)
    );
    assert_eq!(wire_calls(&h, PREVIEW).len(), 7);
    let files = snapshot.file_patches.as_ref().unwrap();
    assert_eq!(files.status("f.rs"), Some(FilePatchStatus::Waiting));
    script(&h, PREVIEW, Ok(file_patch("f.rs", "f.rs", "at-boundary")));
    files.load_next("f.rs");
    let (snapshot, _watch) = until(&mut h, watch, |s| {
        s.shown_patch
            .as_deref()
            .is_some_and(|patch| patch.contains("+at-boundary"))
    });
    assert_eq!(
        snapshot.file_patches.as_ref().unwrap().status("f.rs"),
        Some(FilePatchStatus::Ready)
    );
}

#[test]
fn a_deferred_git_type_change_keeps_both_blocks_for_the_path() {
    let patch = "diff --git a/link b/link\ndeleted file mode 100644\n--- a/link\n+++ /dev/null\n@@ -1 +0,0 @@\n-regular file\ndiff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1 @@\n+target\n";
    let snapshot = settled_single_file("link", repo_preview(patch));
    let shown = snapshot.shown_patch.as_deref().unwrap();
    assert!(shown.contains("-regular file"));
    assert!(shown.contains("+target"));
    assert_eq!(snapshot.shown_files.len(), 2);
}

#[test]
fn an_unrequested_file_in_a_patch_reply_is_refused() {
    let snapshot = settled_single_file("wanted", file_patch("other", "other", "wrong-patch"));
    assert_eq!(
        snapshot.file_patches.as_ref().unwrap().status("wanted"),
        Some(FilePatchStatus::Failed)
    );
    assert!(
        !snapshot
            .shown_patch
            .as_deref()
            .unwrap()
            .contains("+wrong-patch")
    );
}

fn single_file_preview(path: &str) -> serde_json::Value {
    let mut preview = repository_file_preview();
    preview["sources"][0]["files"] = json!([file_stat(path, None)]);
    preview
}

fn settled_single_file(path: &'static str, reply: serde_json::Value) -> Rc<DiffPanelSnapshot> {
    let mut h = Harness::new("env");
    let service = repository(&mut h).diff_panel();
    script(&h, PREVIEW, Ok(single_file_preview(path)));
    script(&h, PREVIEW, Ok(reply));
    until(&mut h, service.watch(key()), move |snapshot| {
        snapshot.file_patches.as_ref().is_some_and(|files| {
            matches!(
                files.status(path),
                Some(FilePatchStatus::Ready | FilePatchStatus::Failed)
            )
        })
    })
    .0
}

#[test]
fn an_empty_truncated_refresh_clears_previously_loaded_code() {
    for toggle_whitespace in [false, true] {
        let mut h = Harness::new("env");
        let client = repository(&mut h);
        let service = client.diff_panel();
        service.set_ignore_whitespace(true);
        script(&h, PREVIEW, Ok(single_file_preview("a.rs")));
        script(
            &h,
            PREVIEW,
            Ok(file_patch("a.rs", "a.rs", "old_whitespace_line")),
        );
        let (_, watch) = until(&mut h, service.watch(key()), |snapshot| {
            snapshot
                .shown_patch
                .as_deref()
                .is_some_and(|text| text.contains("old_whitespace_line"))
        });
        let mut refreshed = single_file_preview("a.rs");
        refreshed["generatedAt"] = json!("2026-12-01T00:00:00Z");
        script(&h, PREVIEW, Ok(refreshed));
        let mut reply = repo_preview("diff --git a/a.rs b/a.rs\n@@ -1 +1 @@\n-before\n+cut");
        reply["sources"][0]["truncated"] = json!(true);
        script(&h, PREVIEW, Ok(reply));
        if toggle_whitespace {
            service.set_ignore_whitespace(false);
        } else {
            service.refresh(&key());
        }
        let (snapshot, _) = until(&mut h, watch, |snapshot| {
            snapshot
                .file_patches
                .as_ref()
                .is_some_and(|files| files.status("a.rs") == Some(FilePatchStatus::Truncated))
        });
        assert_eq!(snapshot.ignore_whitespace, !toggle_whitespace);
        assert!(
            !snapshot
                .shown_patch
                .as_deref()
                .unwrap()
                .contains("old_whitespace_line")
        );
    }
}

#[test]
fn deferred_working_tree_and_commit_files_use_the_preview_sources() {
    for (scope, kind, base, commit) in [
        ("unstaged", "working-tree", "HEAD", None),
        ("commit:abc123", "commit", "topic", Some("abc123def456")),
    ] {
        let mut h = Harness::new("env");
        let service = repository(&mut h).diff_panel();
        h.run(service.select_base_ref(&key(), Some("topic")))
            .unwrap();
        h.run(service.select_scope(&key(), scope)).unwrap();
        let mut preview = repo_preview("");
        let source = &mut preview["sources"][0];
        source["kind"] = json!(kind);
        source["id"] = json!(commit.unwrap_or(kind));
        source["baseRef"] = json!(if commit.is_some() { "parent" } else { base });
        source["patchesDeferred"] = json!(true);
        source["files"] = json!([file_stat("a.rs", None)]);
        script(&h, PREVIEW, Ok(preview));
        let mut patch = file_patch("a.rs", "a.rs", "file-from-source");
        patch["sources"][0]["kind"] = json!(kind);
        script(&h, PREVIEW, Ok(patch));

        let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| {
            s.shown_patch
                .as_deref()
                .is_some_and(|p| p.contains("+file-from-source"))
        });
        assert!(snapshot.view.banners.is_empty());
        let calls = wire_calls(&h, PREVIEW);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["file"]["sourceKind"], kind);
        assert_eq!(calls[1]["commitSha"], json!(commit));
        assert_eq!(calls[1]["baseRef"], base);
    }
}

#[test]
fn stale_file_demand_does_not_replay_on_the_replacement_connection() {
    let mut h = Harness::new("env");
    let client = repository(&mut h);
    let service = client.diff_panel();
    script(&h, PREVIEW, Ok(repository_file_preview()));
    script_file_patches(
        &h,
        ["a.rs", "b.rs", "c.rs", "d.rs"].map(|path| (path, file_patch(path, path, "old-session"))),
    );
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| {
        s.file_patches
            .as_ref()
            .is_some_and(|files| files.status("d.rs") == Some(FilePatchStatus::Ready))
    });
    let stale = snapshot.file_patches.clone().unwrap();
    h.server().hang_up();
    h.settle();
    h.advance(10_000);
    grant_repository_reads(&client);

    assert!(!stale.request("f.rs"), "the old tree reveal is refused");
    assert!(!stale.load_next("e.rs"), "the old viewport load is refused");
    assert!(!stale.retry("a.rs"), "an old retry is refused");
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (snapshot, _watch) = until(&mut h, watch, |s| {
        s.shown_patch.as_deref().is_some_and(|p| p.contains("+new"))
    });
    assert!(snapshot.file_patches.is_none());
    assert!(
        !wire_calls(&h, PREVIEW)
            .iter()
            .any(|call| call["file"]["path"] == "f.rs")
    );
}

#[test]
fn changes_rereads_its_patch_after_a_new_checkpoint() {
    assert_git_patch_updates("branch", "branch-range");
}

#[test]
fn uncommitted_rereads_its_patch_after_a_new_checkpoint() {
    assert_git_patch_updates("unstaged", "working-tree");
}

fn assert_git_patch_updates(scope: &str, source: &str) {
    let mut h = Harness::new("env");
    let (updates, stream) = mpsc::unbounded();
    {
        let mut state = h.server().state.borrow_mut();
        state.thread_updates.insert("t1".into(), stream);
        state.extra_methods.push((PREVIEW, t3_rpc::CallKind::Unary));
    }
    let client = paired(&mut h);
    client
        .client(&key().environment)
        .unwrap()
        .session()
        .unwrap()
        .update_grants(SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into(), "filesystem:read".into()].into(),
        });
    let service = client.diff_panel();
    h.run(service.select_scope(&key(), scope)).unwrap();
    let preview = |diff| {
        Ok(
            json!({"cwd":"/workspace/project","generatedAt":NOW,"sources":[{
                "id":source,"kind":source,"title":"Git diff","baseRef":null,"headRef":null,
                "diff":diff,"diffHash":"hash","truncated":false
            }]}),
        )
    };
    script(&h, PREVIEW, preview(PATCH));
    let latest = Rc::new(RefCell::new(None));
    let record = latest.clone();
    let mut watch = service.watch(key());
    h.spawn(async move {
        while let Some(snapshot) = watch.next().await {
            record.replace(Some(snapshot));
        }
    });
    let shown = || latest.borrow().as_ref().and_then(|s| s.shown_patch.clone());
    h.settle();
    assert!(shown().is_some_and(|p| p.contains("+new")));

    let send_checkpoint = |sequence, new_checkpoint| {
        let mut snapshot = snapshot_with_checkpoints();
        snapshot["snapshotSequence"] = json!(sequence);
        snapshot["projection"]["checkpoints"]
            .as_array_mut()
            .unwrap()
            .push(new_checkpoint);
        updates
            .unbounded_send(vec![snapshot, json!({"kind":"synchronized"})])
            .unwrap();
    };
    let mut next = checkpoint("c3", "r3", 3);
    next["capturedAt"] = json!("2026-11-30T12:00:00.000Z");
    let new_patch = PATCH.replace("+new", "+after_checkpoint");
    script(&h, PREVIEW, preview(new_patch.as_str()));
    send_checkpoint(2, next.clone());
    h.settle();
    let previews = |h: &Harness| {
        h.server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .filter(|(tag, _)| tag == PREVIEW)
            .map(|(_, payload)| payload.clone())
            .collect::<Vec<_>>()
    };
    let calls = previews(&h);
    assert_eq!(
        calls.len(),
        2,
        "a new checkpoint refetches the {scope} patch"
    );
    assert_eq!(calls[1]["sourceKind"], source);
    assert!(shown().is_some_and(|p| p.contains("+after_checkpoint")));

    send_checkpoint(3, next);
    h.settle();
    assert_eq!(
        previews(&h).len(),
        2,
        "a repeated checkpoint does not refetch the patch"
    );

    script(
        &h,
        PREVIEW,
        Err(json!({"_tag":"GitCommandError","operation":PREVIEW,
        "command":"git diff","cwd":"/workspace/project","detail":"index.lock exists"})),
    );
    let mut failed_checkpoint = checkpoint("c4", "r4", 3);
    failed_checkpoint["capturedAt"] = json!("2026-11-30T12:01:00.000Z");
    send_checkpoint(4, failed_checkpoint);
    h.settle();
    assert_eq!(previews(&h).len(), 3);
    assert!(
        latest
            .borrow()
            .as_ref()
            .is_some_and(|snapshot| !snapshot.refreshing && snapshot.view.error.is_none())
    );
    assert!(
        shown().is_some_and(|p| p.contains("+after_checkpoint")),
        "a failed automatic re-read keeps the visible patch"
    );

    script(&h, PREVIEW, preview(PATCH));
    service.refresh(&key());
    h.settle();
    assert_eq!(previews(&h).len(), 4);
    assert!(shown().is_some_and(|p| p.contains("+new")));
}

#[test]
fn reusing_a_checkpoint_ordinal_on_the_same_stream_reads_a_fresh_patch() {
    let mut h = Harness::new("env");
    let (updates, stream) = mpsc::unbounded();
    h.server()
        .state
        .borrow_mut()
        .thread_updates
        .insert("t1".into(), stream);
    let c = paired(&mut h);
    let service = c.diff_panel();
    let turn_diff = "orchestration.getTurnDiff";
    script(
        &h,
        turn_diff,
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (old, watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    assert_eq!(old.resolved.section_id, "turn:r2");

    let mut rewound = snapshot_with_checkpoints();
    rewound["snapshotSequence"] = json!(2);
    rewound["projection"]["checkpoints"][1] = checkpoint("c3", "r3", 2);
    let new_patch = PATCH.replace("+new", "+rewound");
    script(
        &h,
        turn_diff,
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":new_patch})),
    );
    updates
        .unbounded_send(vec![rewound, json!({"kind":"synchronized"})])
        .unwrap();
    let (first, watch) = until(&mut h, watch, |s| s.resolved.section_id == "turn:r3");
    assert_ne!(
        first.shown_patch, old.shown_patch,
        "ordinal 2 still shows the old patch"
    );
    let fresh = if first.shown_patch.is_some() {
        first
    } else {
        until(&mut h, watch, |s| s.shown_patch.is_some()).0
    };
    assert!(
        fresh.shown_patch.as_deref().unwrap().contains("+rewound"),
        "the replacement checkpoint must show its own patch"
    );
    assert_eq!(h.server().thread_subscribes("t1"), 1);
    let state = h.server().state.borrow();
    let calls: Vec<_> = state
        .rpc_calls
        .iter()
        .filter(|(tag, _)| tag == turn_diff)
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls[0].1, calls[1].1,
        "the RPC input reuses the same ordinals"
    );
}

#[test]
fn reconnect_checks_the_new_checkpoint_before_showing_its_patch() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    let service = c.diff_panel();
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (_, mut watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());

    h.server().hang_up();
    h.settle();
    let disconnected = h.run(async move { (watch.next().await.unwrap(), watch) });
    assert!(disconnected.0.shown_patch.is_none());

    let mut snapshot = thread_snapshot("t1");
    snapshot["projection"]["checkpoints"] =
        json!([checkpoint("c1", "r1", 1), checkpoint("c3", "r3", 2)]);
    h.server()
        .state
        .borrow_mut()
        .thread_snapshots
        .insert("t1".into(), snapshot);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":""})),
    );
    h.advance(10_000);
    let (snapshot, _watch) = until(&mut h, disconnected.1, |s| {
        s.view.body
            == DiffBody::Empty {
                no_net_changes: true,
            }
    });
    assert_eq!(snapshot.resolved.section_id, "turn:r3");
    assert_eq!(
        h.server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .filter(|(tag, _)| tag == "orchestration.getTurnDiff")
            .count(),
        2
    );
}

#[test]
fn review_comments_during_a_choice_only_question_stay_in_the_thread_draft() {
    comment_stays_in_the_thread_draft(
        json!({"id":"scope","header":"Scope","question":"Which scope?","allowCustomAnswer":false,
               "options":[{"label":"All","description":"Every file"}]}),
        json!({"type":"live","providerSessionId":"session"}),
    );
}

#[test]
fn review_comments_during_a_question_that_cannot_be_answered_stay_in_the_thread_draft() {
    comment_stays_in_the_thread_draft(
        json!({"id":"scope","header":"Scope","question":"Which scope?","options":[]}),
        json!({"type":"not_resumable","reason":"The session ended."}),
    );
}

fn comment_stays_in_the_thread_draft(question: serde_json::Value, capability: serde_json::Value) {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, _watch) = until(&mut h, service.watch(key()), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });
    let store = c.store();
    let generation = store.snapshot().environments[&key().environment].session;
    store.update_thread(&key(), generation, |thread| {
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.runtime_requests.push(
            serde_json::from_value(json!({"id":"request","nodeId":"node","providerTurnId":null,
                "nativeRequestRef":null,"kind":"user_input","status":"pending",
                "responseCapability":capability,
                "createdAt":NOW,"resolvedAt":null}))
            .unwrap(),
        );
        projection.turn_items.push(
            serde_json::from_value(json!({"type":"user_input_request","id":"input-item",
            "threadId":"t1","runId":null,"nodeId":"node","providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,
            "status":"running","title":null,"startedAt":null,"completedAt":null,
            "updatedAt":NOW,"requestId":"request","questions":[question]}))
            .unwrap(),
        );
        true
    });
    let questions = c.pending_user_input(&key());
    let question_draft = questions.view().unwrap().question_draft_key.clone();
    let drafts = c.composer_drafts();
    let normal = drafts.thread_draft_key(&key());
    service
        .add_review_comment(&key(), &snapshot, Side::New, (1, 1), "A note for later")
        .unwrap();
    // The web inserts the reference only into an answer editor that takes text; a
    // choice-only question leaves it in the thread draft, where the next send reads it.
    assert!(
        drafts
            .view_key(&normal)
            .prompt
            .contains("t3-context://v1/review-comment/"),
        "{:?}",
        drafts.view_key(&normal).prompt
    );
    assert!(
        !drafts
            .view_key(&question_draft)
            .prompt
            .contains("t3-context://"),
        "{:?}",
        drafts.view_key(&question_draft).prompt
    );
}

#[test]
fn deleting_a_range_comment_leaves_neighboring_prompt_content_and_references() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":PATCH})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| s.shown.is_some());
    service
        .add_review_comment(&key(), &snapshot, Side::New, (2, 0), "Upward selection")
        .unwrap();
    service
        .add_review_comment(&key(), &snapshot, Side::New, (1, 1), "Retained")
        .unwrap();
    let (saved, watch) = until(&mut h, watch, |s| s.annotations.len() == 2);
    let upward = saved
        .annotations
        .iter()
        .find(|entry| entry.text == "Upward selection")
        .unwrap();
    let retained = saved
        .annotations
        .iter()
        .find(|entry| entry.text == "Retained")
        .unwrap();
    assert_eq!((upward.range_label.as_str(), upward.line), ("10 to 12", 0));
    let drafts = c.composer_drafts();
    let draft = drafts.thread_draft_key(&key());
    let previous = drafts.view_key(&draft).prompt.clone();
    let references = t3_client::view_logic::context_references::collect_references(&previous);
    assert_eq!(references.len(), 2);
    let token = |id: &str| {
        let reference = references
            .iter()
            .find(|reference| reference.context_id.ends_with(id))
            .unwrap();
        &previous[reference.start..reference.end]
    };
    let prompt = format!(
        "Before {} between {} after",
        token(&upward.id),
        token(&retained.id)
    );
    drafts.set_prompt_key(&draft, prompt, usize::MAX).unwrap();
    service.remove_review_comment(&key(), &upward.id).unwrap();
    let (remaining, _) = until(&mut h, watch, |s| s.annotations.len() == 1);
    assert_eq!(remaining.annotations[0].id, retained.id);
    assert_eq!(
        drafts.view_key(&draft).prompt.as_ref(),
        format!("Before between {} after", token(&retained.id))
    );
}

#[test]
fn selected_file_coordinates_remap_when_earlier_files_are_hidden() {
    let mut h = Harness::new("env");
    let c = paired(&mut h);
    let (a, b) = PATCH.split_once("diff --git a/src/a.test.ts").unwrap();
    let patch = format!("diff --git a/src/a.test.ts{b}{a}");
    script(
        &h,
        "orchestration.getTurnDiff",
        Ok(json!({"fromTurnCount":1,"toTurnCount":2,"threadId":"t1","diff":patch})),
    );
    let service = c.diff_panel();
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    let (snapshot, watch) = until(&mut h, service.watch(key()), |s| s.shown.is_some());
    assert!(snapshot.capture_comment_range(Side::New, (0, 1)).is_none());
    let range = snapshot.capture_comment_range(Side::New, (3, 1)).unwrap();
    assert_eq!(range.lines, (10, 12));
    assert_eq!(snapshot.comment_view_range(&range), Some((1, 3)));
    h.run(service.set_hide_test_files(true)).unwrap();
    let (hidden, _) = until(&mut h, watch, |s| s.hide_test_files);
    assert_eq!(hidden.comment_view_range(&range), Some((0, 2)));
}

#[test]
fn recorded_file_changes_refuse_a_replaced_session_before_sending() {
    use t3_client::ClientError;
    use t3_contracts::{
        base_schemas::TurnItemId, orchestration_v2::OrchestrationV2GetTurnItemInput,
    };
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push(("orchestration.getTurnItem", t3_rpc::CallKind::Unary));
    script(&h, "orchestration.getTurnItem", Ok(json!({"item":null})));
    let c = paired(&mut h);
    let detail = c.diff_panel().file_change_detail(
        key(),
        OrchestrationV2GetTurnItemInput {
            thread_id: key().thread,
            item_id: TurnItemId("edit".into()),
            revision: Some(Some(NOW.into())),
        },
    );
    h.run(c.reconnect(&key().environment)).unwrap();
    assert!(matches!(h.run(detail), Err(ClientError::SessionChanged)));
    assert!(
        !h.server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .any(|(tag, _)| { tag == "orchestration.getTurnItem" })
    );
}

#[test]
fn an_interrupted_recorded_file_change_read_stays_delivery_unknown() {
    use t3_client::ClientError;
    use t3_contracts::{
        base_schemas::TurnItemId, orchestration_v2::OrchestrationV2GetTurnItemInput,
    };
    const DETAIL: &str = "orchestration.getTurnItem";
    let mut h = Harness::new("env");
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push((DETAIL, t3_rpc::CallKind::Unary));
    let c = paired(&mut h);
    let calls = Rc::new(std::cell::Cell::new(0));
    let seen = calls.clone();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        (request.tag == DETAIL).then(|| {
            seen.set(seen.get() + 1);
            t3_rpc::HandlerOutput::Unary(futures::future::pending().boxed_local())
        })
    }));
    let detail = c.diff_panel().file_change_detail(
        key(),
        OrchestrationV2GetTurnItemInput {
            thread_id: key().thread,
            item_id: TurnItemId("edit".into()),
            revision: Some(Some(NOW.into())),
        },
    );
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    h.spawn(async move {
        output.replace(Some(detail.await));
    });
    h.settle();
    assert_eq!(calls.get(), 1, "the old session received the request");
    assert!(result.borrow().is_none());
    h.server().hang_up();
    h.settle();
    assert!(matches!(
        *result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
    h.run(c.reconnect(&key().environment)).unwrap();
    assert_eq!(calls.get(), 1);
}

#[test]
fn saved_range_comments_survive_refresh_and_base_ref_changes() {
    let mut h = Harness::new("env");
    let runtime = repository(&mut h);
    let service = runtime.diff_panel();
    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    let (initial, watch) = until(&mut h, service.watch(key()), |s| s.shown.is_some());
    service
        .add_review_comment(&key(), &initial, Side::New, (0, 2), "Keep this range")
        .unwrap();
    let (saved, watch) = until(&mut h, watch, |s| !s.annotations.is_empty());
    let anchor = saved.annotations[0].clone();

    script(
        &h,
        PREVIEW,
        Ok(repo_preview(&PATCH.replace("+new", "+refreshed"))),
    );
    service.refresh(&key());
    let (refreshed, watch) = until(&mut h, watch, |s| {
        s.shown_patch
            .as_deref()
            .is_some_and(|patch| patch.contains("+refreshed"))
    });
    assert_eq!(
        refreshed.annotations.as_slice(),
        std::slice::from_ref(&anchor)
    );

    let (_, other_file) = PATCH.split_once("diff --git a/src/a.test.ts").unwrap();
    script(
        &h,
        PREVIEW,
        Ok(repo_preview(&format!(
            "diff --git a/src/a.test.ts{other_file}"
        ))),
    );
    h.run(service.select_comparison_base(&refreshed.base_refs.clone().unwrap(), Some("release")))
        .unwrap();
    let (removed, watch) = until(&mut h, watch, |s| {
        s.shown_files.len() == 1 && s.shown_files[0].1 == "src/a.test.ts"
    });
    assert!(removed.annotations.is_empty());
    let drafts = runtime.composer_drafts();
    let saved_prompt = drafts
        .view_key(&drafts.thread_draft_key(&key()))
        .prompt
        .clone();
    assert!(saved_prompt.contains("t3-context://v1/review-comment/"));

    script(&h, PREVIEW, Ok(repo_preview(PATCH)));
    h.run(service.select_comparison_base(&removed.base_refs.clone().unwrap(), None))
        .unwrap();
    let (restored, _watch) = until(&mut h, watch, |s| s.shown_files.len() == 2);
    assert_eq!(restored.annotations.as_slice(), [anchor]);
}

const ITEM_DETAIL: &str = "orchestration.getTurnItem";

fn tool_detail_request(
    thread_id: t3_contracts::base_schemas::ThreadId,
) -> t3_contracts::orchestration_v2::OrchestrationV2GetTurnItemInput {
    t3_contracts::orchestration_v2::OrchestrationV2GetTurnItemInput {
        thread_id,
        item_id: t3_contracts::base_schemas::TurnItemId("edit".into()),
        revision: Some(Some(NOW.into())),
    }
}

fn recorded_item(id: &str, thread_id: &str) -> serde_json::Value {
    json!({
        "id":id,"threadId":thread_id,"runId":null,"nodeId":null,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":1,
        "title":null,"startedAt":null,"completedAt":null,"updatedAt":NOW,
        "type":"file_change","status":"completed","fileName":"src/a.ts","diffStr":PATCH
    })
}

fn detail_environment(h: &mut Harness) -> ClientRuntime<TestPlatform> {
    h.server()
        .state
        .borrow_mut()
        .extra_methods
        .push((ITEM_DETAIL, t3_rpc::CallKind::Unary));
    paired(h)
}

#[test]
fn a_file_change_input_cannot_address_another_thread() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    script(&h, ITEM_DETAIL, Ok(json!({"item":null})));
    let read = c
        .diff_panel()
        .file_change_detail(key(), tool_detail_request(thread("other")));
    assert!(matches!(
        h.run(read),
        Err(t3_client::ClientError::SessionChanged)
    ));
    assert!(wire_calls(&h, ITEM_DETAIL).is_empty());
}

#[test]
fn a_finished_tool_reply_is_refused_if_the_session_changes_before_resume() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    script(
        &h,
        ITEM_DETAIL,
        Ok(json!({"item":recorded_item("edit", "t1")})),
    );
    let mut read = c
        .diff_panel()
        .file_change_detail(key(), tool_detail_request(key().thread));
    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
    assert!(read.as_mut().poll(&mut cx).is_pending());
    h.settle();
    assert_eq!(wire_calls(&h, ITEM_DETAIL).len(), 1);
    h.server().hang_up();
    h.settle();
    assert!(matches!(
        h.run(read),
        Err(t3_client::ClientError::SessionChanged)
    ));
    assert_eq!(wire_calls(&h, ITEM_DETAIL).len(), 1);
}

#[test]
fn recorded_file_change_replies_must_match_both_ids() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    for (id, thread, expected) in [
        ("edit", "t1", true),
        ("other", "t1", false),
        ("edit", "elsewhere", false),
    ] {
        script(
            &h,
            ITEM_DETAIL,
            Ok(json!({"item":recorded_item(id, thread)})),
        );
        let read = c
            .diff_panel()
            .file_change_detail(key(), tool_detail_request(key().thread));
        assert_eq!(h.run(read).unwrap().is_some(), expected, "{id} {thread}");
    }
}

#[test]
fn a_tool_read_refused_at_send_time_is_session_changed() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    use t3_client::rpc::{RpcCallError, RpcEndpoint};
    use t3_contracts::rpc::WsOrchestrationV2GetTurnItemRpc;

    let input = tool_detail_request(key().thread);
    let read = c.diff_panel().file_change_detail(key(), input.clone());
    let endpoint = c.client(&key().environment).unwrap().session().unwrap();
    let mut cx = std::task::Context::from_waker(futures::task::noop_waker_ref());
    // Fill the real endpoint's pending-call slots without driving the socket.
    // The binding is still valid when the new read hits the synchronous refusal.
    let mut occupying = Vec::new();
    for _ in 0..512 {
        let mut call = Box::pin(endpoint.command::<WsOrchestrationV2GetTurnItemRpc>(input.clone()));
        match call.as_mut().poll(&mut cx) {
            std::task::Poll::Pending => occupying.push(call),
            std::task::Poll::Ready(Err(RpcCallError::NotSent(_))) => break,
            other => panic!("expected a pending read or a send limit: {other:?}"),
        }
    }
    assert!(!occupying.is_empty() && occupying.len() < 512);
    let result = read.now_or_never();
    assert!(
        matches!(result, Some(Err(t3_client::ClientError::SessionChanged))),
        "{result:?}"
    );
    assert!(wire_calls(&h, ITEM_DETAIL).is_empty());
}

#[test]
fn a_selected_tool_call_reads_a_new_recorded_revision_without_reopening() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let initial = tool_detail_request(key().thread);
    script(&h, ITEM_DETAIL, Ok(json!({"item":null})));
    h.run(service.select_tool_call(&key(), initial.clone()))
        .unwrap();
    let (empty, watch) = until(&mut h, service.watch(key()), |s| {
        s.resolved.is_tool_call() && matches!(s.view.body, DiffBody::Empty { .. })
    });
    assert_eq!(empty.resolved.section_id, "tool-call:t1:edit");
    assert_eq!(wire_calls(&h, ITEM_DETAIL).len(), 1);

    let mut updated = recorded_item("edit", "t1");
    updated["updatedAt"] = json!("2026-12-02T12:00:01Z");
    let item = serde_json::from_value(updated.clone()).unwrap();
    let revision = t3_client::work_log::turn_item_detail_revision(&item);
    assert_ne!(initial.revision, Some(Some(revision.clone())));
    script(&h, ITEM_DETAIL, Ok(json!({"item":updated})));
    let key = key();
    let generation = c.store().snapshot().environments[&key.environment].session;
    c.store().update_thread(&key, generation, |thread| {
        let projection = Rc::make_mut(thread.projection.as_mut().unwrap());
        projection.visible_turn_items.push(serde_json::from_value(json!({
            "position":0,"visibility":"local","sourceThreadId":"t1","sourceItemId":"edit","item":item
        })).unwrap());
        true
    });
    let (loaded, watch) = until(&mut h, watch, |s| matches!(s.view.body, DiffBody::Files(_)));
    assert_eq!(loaded.resolved.section_id, empty.resolved.section_id);
    drop(watch);
    let (reopened, _watch) = until(&mut h, service.watch(key), |s| {
        matches!(s.view.body, DiffBody::Files(_))
    });
    assert_eq!(reopened.shown_patch, loaded.shown_patch);
    let calls = wire_calls(&h, ITEM_DETAIL);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1]["revision"], revision);
}

#[test]
fn reopening_a_refused_tool_detail_starts_one_fresh_read() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let target = tool_detail_request(key().thread);

    let reads = Rc::new(std::cell::Cell::new(0));
    let calls = reads.clone();
    let watch = service.watch_with_tool_detail(key(), move |_, _| {
        let attempt = calls.get();
        calls.set(attempt + 1);
        async move {
            if attempt == 0 {
                Err(t3_client::ClientError::SessionChanged)
            } else {
                Ok(None)
            }
        }
        .boxed_local()
    });
    h.run(service.select_tool_call(&key(), target.clone()))
        .unwrap();
    let (_, mut watch) = until(&mut h, watch, |s| s.view.error.is_some());
    assert_eq!(reads.get(), 1);
    h.run(service.select_tool_call(&key(), target)).unwrap();
    let (send, loaded) = oneshot::channel();
    h.spawn(async move {
        while let Some(snapshot) = watch.next().await {
            if snapshot.view.error.is_none() && matches!(snapshot.view.body, DiffBody::Empty { .. })
            {
                send.send(()).unwrap();
                break;
            }
        }
    });
    h.settle();
    assert_eq!(
        reads.get(),
        2,
        "reselecting a refused call starts one fresh read"
    );
    assert_eq!(loaded.now_or_never(), Some(Ok(())));
}

#[test]
fn reopening_a_tool_detail_with_unknown_delivery_does_not_replay_it() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let target = tool_detail_request(key().thread);
    let reads = Rc::new(std::cell::Cell::new(0));
    let calls = reads.clone();
    let watch = service.watch_with_tool_detail(key(), move |_, _| {
        calls.set(calls.get() + 1);
        async { Err(t3_client::ClientError::DeliveryUnknown) }.boxed_local()
    });
    h.run(service.select_tool_call(&key(), target.clone()))
        .unwrap();
    let (_, mut watch) = until(&mut h, watch, |s| s.view.error.is_some());
    h.run(service.select_tool_call(&key(), target)).unwrap();
    h.settle();
    assert!(watch.next().now_or_never().is_none());
    assert_eq!(reads.get(), 1);
}

#[test]
fn a_selected_tool_call_refuses_a_replacement_session_before_mounting() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    h.run(service.select_tool_call(&key(), tool_detail_request(key().thread)))
        .unwrap();
    let original = c.store().snapshot().environments[&key().environment].session;
    h.run(c.reconnect(&key().environment)).unwrap();
    assert_ne!(
        original,
        c.store().snapshot().environments[&key().environment].session
    );
    script(&h, ITEM_DETAIL, Ok(json!({"item": null})));
    let (settled, _) = until(&mut h, service.watch(key()), |s| {
        s.resolved.is_tool_call() && !matches!(s.view.body, DiffBody::Loading(_))
    });
    assert_eq!(
        settled.view.error.as_deref(),
        Some(t3_client::ClientError::SessionChanged.to_string().as_str())
    );
    assert!(wire_calls(&h, ITEM_DETAIL).is_empty());
}

#[test]
fn an_open_tool_call_requests_each_revision_once() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let mut target = tool_detail_request(key().thread);
    let reads = Rc::new(RefCell::new(Vec::new()));
    let make_watch = || {
        let reads = reads.clone();
        service.watch_with_tool_detail(key(), move |_, input| {
            let revision = input.revision.flatten().unwrap();
            let mut seen = reads.borrow_mut();
            // Fail on the first duplicate, inside dispatch, before the watcher can requeue.
            assert!(
                !seen.contains(&revision),
                "duplicate detail read for {revision}"
            );
            seen.push(revision);
            futures::future::ready(Ok(None)).boxed_local()
        })
    };
    for revision in ["live", NOW] {
        target.revision = Some(Some(revision.into()));
        h.run(service.select_tool_call(&key(), target.clone()))
            .unwrap();
        drop(until(&mut h, make_watch(), |s| {
            matches!(s.view.body, DiffBody::Empty { .. })
        }));
        drop(until(&mut h, make_watch(), |s| {
            matches!(s.view.body, DiffBody::Empty { .. })
        }));
    }
    assert_eq!(reads.borrow().as_slice(), ["live", NOW]);
}

#[test]
fn leaving_tool_call_scope_releases_its_cached_read() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let target = tool_detail_request(key().thread);
    let first = recorded_item("edit", "t1");
    let mut second = first.clone();
    second["diffStr"] = json!(PATCH.replace("+new\n", "+reread\n"));
    script(&h, ITEM_DETAIL, Ok(json!({"item": first})));
    script(&h, ITEM_DETAIL, Ok(json!({"item": second})));

    h.run(service.select_tool_call(&key(), target.clone()))
        .unwrap();
    let (before, _) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    assert!(before.shown_patch.as_ref().unwrap().contains("+new\n"));
    h.run(service.select_turn(&key(), RunId("r2".into()), None))
        .unwrap();
    h.run(service.select_tool_call(&key(), target)).unwrap();
    let (after, _) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    assert!(after.shown_patch.as_ref().unwrap().contains("+reread\n"));
    assert_eq!(wire_calls(&h, ITEM_DETAIL).len(), 2);
}

#[test]
fn recorded_tool_calls_filter_whitespace_without_refetching_the_item() {
    let mut h = Harness::new("env");
    let c = detail_environment(&mut h);
    let service = c.diff_panel();
    let mut item = recorded_item("edit", "t1");
    item["diffStr"] = json!(
        "diff --git a/src/a.ts b/src/a.ts\n@@ -10,2 +10,2 @@\n-const gap = 1;\n-old\n+const\u{feff}gap=1;\n+new\n"
    );
    script(&h, ITEM_DETAIL, Ok(json!({"item": item})));
    service.set_ignore_whitespace(false);
    h.run(service.select_tool_call(&key(), tool_detail_request(key().thread)))
        .unwrap();
    let (original, watch) = until(&mut h, service.watch(key()), |s| s.shown_patch.is_some());
    assert_eq!(original.view.stat.unwrap().additions, 2);
    assert_eq!(original.view.stat.unwrap().deletions, 2);

    service.set_ignore_whitespace(true);
    let (filtered, watch) = until(&mut h, watch, |s| s.ignore_whitespace);
    assert_eq!(filtered.view.stat.unwrap().additions, 1);
    assert_eq!(filtered.view.stat.unwrap().deletions, 1);
    let patch = filtered.shown_patch.as_ref().unwrap();
    assert!(
        patch.contains(" const\u{feff}gap=1;\n-old\n+new\n"),
        "{patch}"
    );
    let range = filtered.capture_comment_range(Side::New, (0, 1)).unwrap();
    assert_eq!(range.lines, (10, 11));
    service.set_ignore_whitespace(false);
    let (restored, _) = until(&mut h, watch, |s| !s.ignore_whitespace);
    assert_eq!(original.shown_patch, restored.shown_patch);
    assert_eq!(wire_calls(&h, ITEM_DETAIL).len(), 1);
}
