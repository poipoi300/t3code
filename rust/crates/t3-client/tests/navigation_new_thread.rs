#![allow(clippy::unwrap_used)]
mod support {
    pub mod fake_server;
}
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use serde_json::{Value, json};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use support::fake_server::*;
use t3_client::{
    ClientError, ClientStore,
    composition::ClientRuntime,
    connection::PairingInput,
    navigation::new_thread::{
        DraftAuthority, DraftEdit, DraftSetupAction, DraftSetupView, NewThreadRuntime,
        NewThreadState, NewThreadView, Target,
    },
    platform::PlatformError,
    services::resources::{Resource, ResourcePolicy},
    thread_views::composer::{
        attachment_intake::AttachmentSession, draft_service::ComposerDraftView,
        target::ComposerTarget, web_models,
    },
    types::{EnvironmentId, Generation, ProjectId},
    view_logic::shell::palette::{Group, Item},
    workspace::ProjectKey,
};

struct FakeDrafts {
    document: Rc<RefCell<Value>>,
    revision: Cell<u64>,
    changed: Resource<()>,
    deny: Cell<bool>,
    checkout_urls: RefCell<Vec<Option<String>>>,
}
impl Default for FakeDrafts {
    fn default() -> Self {
        Self {
            document: Rc::new(RefCell::new(
                json!({"draftsByThreadKey":{},"draftThreadsByThreadKey":{},"logicalProjectDraftThreadKeyByLogicalProjectKey":{}}),
            )),
            revision: Cell::new(0),
            changed: Resource::new(ResourcePolicy::default(), Generation::default()),
            deny: Cell::new(false),
            checkout_urls: RefCell::default(),
        }
    }
}
impl DraftAuthority for FakeDrafts {
    fn creation(
        &self,
        mut creation: t3_client::thread_views::outbox::QueuedCreation,
        checkout_url: Option<String>,
    ) -> Result<t3_client::thread_views::outbox::QueuedCreation, ClientError> {
        self.checkout_urls.borrow_mut().push(checkout_url.clone());
        creation.checkout_pull_request_url = checkout_url;
        if creation.checkout_pull_request_url.is_some() {
            creation.pull_request_reference = None;
        }
        Ok(creation)
    }
    fn document(&self) -> Rc<RefCell<Value>> {
        self.document.clone()
    }
    fn changes(&self) -> LocalBoxStream<'static, ()> {
        self.changed.observe(0).map(|_| ()).boxed_local()
    }
    fn view(&self, id: &str) -> Rc<ComposerDraftView> {
        let d = self.document.borrow();
        Rc::new(ComposerDraftView {
            draft_key: id.into(),
            revision: self.revision.get(),
            prompt: d["draftsByThreadKey"][id]["prompt"]
                .as_str()
                .unwrap_or_default()
                .into(),
            cursor: d["draftsByThreadKey"][id]["cursor"].as_u64().unwrap_or(0) as usize,
            loaded: true,
            writable: !self.deny.get(),
            error: None,
        })
    }
    fn update(&self, change: DraftEdit) -> Result<bool, ClientError> {
        if self.deny.get() {
            return Err(PlatformError::Denied("draft".into()).into());
        }
        let before = self.document.borrow().clone();
        let mut after = before.clone();
        change(&mut after)?;
        if before == after {
            return Ok(false);
        }
        *self.document.borrow_mut() = after;
        self.revision.set(self.revision.get() + 1);
        self.changed.invalidate();
        Ok(true)
    }
    fn set_prompt(&self, id: &str, prompt: String, cursor: usize) -> Result<u64, ClientError> {
        let id = id.to_owned();
        self.update(Box::new(move |doc| {
            web_models::set_prompt(doc, &id, &prompt);
            doc["draftsByThreadKey"][&id]["cursor"] =
                json!(cursor.min(prompt.encode_utf16().count()));
            Ok(())
        }))?;
        Ok(self.revision.get())
    }
    fn load(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        futures::future::ready(if self.deny.get() {
            Err(PlatformError::Denied("draft".into()).into())
        } else {
            Ok(())
        })
        .boxed_local()
    }
    fn clear_revision(&self, id: &str, expected: u64) -> Result<bool, ClientError> {
        if self.revision.get() != expected {
            return Ok(false);
        }
        let id = id.to_owned();
        self.update(Box::new(move |doc| {
            web_models::clear_content(doc, &id);
            Ok(())
        }))
    }
    fn flush(&self) -> LocalBoxFuture<'static, Result<bool, ClientError>> {
        futures::future::ready(Ok(true)).boxed_local()
    }
    fn attachments(&self, _: &ComposerTarget) -> Result<AttachmentSession, ClientError> {
        Err(ClientError::Unsupported("test attachment intake"))
    }
}
fn setup() -> (
    Harness,
    ClientRuntime<TestPlatform>,
    NewThreadRuntime<TestPlatform>,
    Rc<FakeDrafts>,
) {
    let mut h = Harness::new("env");
    h.server().state.borrow_mut().extra_methods.extend([
        ("orchestration.launchThread", t3_rpc::CallKind::Unary),
        ("subscribeWorktreeSetup", t3_rpc::CallKind::Stream),
        ("worktreeSetup.cancel", t3_rpc::CallKind::Unary),
    ]);
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(|request| {
        if request.tag == "orchestration.subscribeShell" {
            let mut shell = shell_snapshot(&["t1", "t2"]);
            let mut second = shell["projects"][0].clone();
            second["id"] = json!("other");
            second["title"] = json!("Other");
            second["workspaceRoot"] = json!("/workspace/other");
            shell["projects"].as_array_mut().unwrap().push(second);
            Some(t3_rpc::HandlerOutput::Stream(
                futures::stream::iter([Ok(vec![
                    json!({"kind":"snapshot","snapshot":shell}),
                    json!({"kind":"synchronized"}),
                ])])
                .chain(futures::stream::pending())
                .boxed_local(),
            ))
        } else {
            None
        }
    }));
    let c = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(c.pair(PairingInput {
        pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
        ..Default::default()
    }))
    .unwrap();
    h.settle();
    let drafts = Rc::new(FakeDrafts::default());
    let service = NewThreadRuntime::with_drafts(
        c.clone(),
        h.platform.clone(),
        Rc::new(NewThreadState::default()),
        drafts.clone(),
    );
    (h, c, service, drafts)
}
fn project(id: &str) -> ProjectKey {
    ProjectKey {
        environment: EnvironmentId("env".into()),
        project: ProjectId(id.into()),
    }
}

#[test]
fn empty_logical_drafts_are_reused_while_invested_drafts_remain_reachable() {
    let (mut h, _client, s, d) = setup();
    let first = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    let reused = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    assert_eq!(first, reused);
    h.server().state.borrow_mut().fail_random = true;
    let handle = s.clone();
    assert_eq!(
        h.run(async move { handle.open_project(project("project"), None, None).await })
            .unwrap(),
        first
    );
    h.server().state.borrow_mut().fail_random = false;
    s.set_prompt(&first, "keep my draft".into(), 4).unwrap();
    let second = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    assert_ne!(first, second);
    assert_eq!(d.view(&first).prompt.as_ref(), "keep my draft");
    assert!(
        d.document.borrow()["draftThreadsByThreadKey"]
            .get(&first)
            .is_some()
    );
}
#[test]
fn new_thread_send_requires_terminal_context_with_text() {
    let (mut host, _client, service, drafts) = setup();
    let open = service.clone();
    let id = host
        .run(async move { open.open_project(project("project"), None, None).await })
        .unwrap();
    let target = Target::Draft(id.clone());
    let has_content = |host: &mut Harness| {
        let service = service.clone();
        let target = target.clone();
        let NewThreadView::Draft(view) = host
            .run(async move { service.resolve(&target).await })
            .unwrap()
        else {
            panic!("expected a draft");
        };
        view.has_content
    };
    for (prompt, text, expected) in [
        ("[T](t3-context://v1/terminal/terminal_x)", "", false),
        ("[T](t3-context://v1/terminal/terminal_x)", "\r\n\n", false),
        (
            "[T](t3-context://v1/terminal/terminal_x)",
            "command output",
            true,
        ),
        ("[T](t3-context://v1/terminal/terminal_x)", " ", true),
        (
            "[T](t3-context://v1/terminal/terminal_missing)",
            "unreferenced output",
            false,
        ),
        ("", "unreferenced output", false),
        (
            "Check this [T](t3-context://v1/terminal/terminal_x)",
            "",
            true,
        ),
        ("[Thread](t3-context://v1/thread/thread-1)", "", true),
    ] {
        let id = id.clone();
        drafts.update(Box::new(move |doc| {
            doc["draftsByThreadKey"][id] = json!({
                "prompt": prompt,
                "terminalContexts": [{"id":"x","terminalLabel":"T","lineStart":1,"lineEnd":1,"text":text}]
            });
            Ok(())
        })).unwrap();
        assert_eq!(has_content(&mut host), expected, "{prompt:?}, {text:?}");
    }
}

#[test]
fn project_retarget_preserves_content_and_empty_drafts_open_the_destinations_existing_session() {
    let (mut h, _client, s, d) = setup();
    let source = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    let destination = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("other"), None, None).await }
        })
        .unwrap();
    h.run({
        let service = s.clone();
        let id = source.clone();
        async move { service.select_project(id, project("other")).await }
    })
    .unwrap();
    assert_eq!(
        h.run({
            let service = s.clone();
            async move { service.resolve(&Target::Draft(source)).await }
        })
        .unwrap(),
        NewThreadView::Navigate(t3_client::navigation::new_thread::Destination::Draft(
            destination
        ))
    );
    let invested = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    s.set_prompt(&invested, "typed 😀 prompt".into(), 9)
        .unwrap();
    h.run({
        let service = s.clone();
        let id = invested.clone();
        async move { service.select_project(id, project("other")).await }
    })
    .unwrap();
    assert_eq!(d.view(&invested).prompt.as_ref(), "typed 😀 prompt");
    assert_eq!(
        d.document.borrow()["draftThreadsByThreadKey"][&invested]["projectId"],
        "other"
    );
}
#[test]
fn denied_authority_retains_saved_content_and_cannot_create_a_session() {
    let (mut h, _client, s, d) = setup();
    let id = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    s.set_prompt(&id, "saved".into(), 5).unwrap();
    let before = d.document.borrow().clone();
    d.deny.set(true);
    assert!(matches!(
        h.run({
            let service = s.clone();
            async move { service.open_project(project("other"), None, None).await }
        }),
        Err(ClientError::Platform(PlatformError::Denied(_)))
    ));
    assert_eq!(*d.document.borrow(), before);
}
#[test]
fn prompt_edits_use_authoritative_revisions_and_stale_send_does_not_enqueue() {
    let (mut h, c, s, d) = setup();
    let id = h
        .run({
            let service = s.clone();
            async move { service.open_project(project("project"), None, None).await }
        })
        .unwrap();
    let old = s.set_prompt(&id, "first".into(), 5).unwrap();
    let current = s.set_prompt(&id, "second".into(), 6).unwrap();
    assert!(current > old);
    assert!(
        h.run({
            let service = s.clone();
            let id = id.clone();
            async move {
                service
                    .submit(id, old, t3_client::operations::ComposerDispatchMode::Auto)
                    .await
            }
        })
        .is_err()
    );
    assert_eq!(d.view(&id).prompt.as_ref(), "second");
    assert!(c.pending_messages(&s.draft_key(&id).unwrap()).is_empty());
}

#[test]
fn revoked_destination_permission_refuses_submission_without_changing_the_draft() {
    let (mut h, c, s, d) = setup();
    let handle = s.clone();
    let id = h
        .run(async move { handle.open_project(project("project"), None, None).await })
        .unwrap();
    let revision = s
        .set_prompt(&id, "keep after revocation".into(), 4)
        .unwrap();
    c.client(&EnvironmentId("env".into()))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into()].into(),
        });
    let handle = s.clone();
    let draft_id = id.clone();
    assert!(matches!(
        h.run(async move {
            handle
                .submit(
                    draft_id,
                    revision,
                    t3_client::operations::ComposerDispatchMode::Auto,
                )
                .await
        }),
        Err(ClientError::PermissionDenied { .. })
    ));
    assert_eq!(d.view(&id).prompt.as_ref(), "keep after revocation");
    assert!(c.pending_messages(&s.draft_key(&id).unwrap()).is_empty());
}

#[test]
fn production_authority_restores_a_rejected_creation_and_releases_busy() {
    let (mut h, c, _, _) = setup();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(|request| {
        (request.tag=="orchestration.launchThread").then(|| {
        let rejection=json!({"_tag":"OrchestrationV2ThreadLaunchError","commandId":request.payload["commandId"],"projectId":"project","message":"provider unavailable"});
        t3_rpc::HandlerOutput::Unary(async move {t3_rpc::Exit::fail(rejection)}.boxed_local())
    })
    }));
    let s = c.new_threads();
    let handle = s.clone();
    let id = h
        .run(async move { handle.open_project(project("project"), None, None).await })
        .unwrap();
    let draft_id = id.clone();
    c.composer_drafts()
        .update(move |doc| {
            web_models::ModelPicks::default().set(
                doc,
                &draft_id,
                Some(
                    &serde_json::from_value(json!({"instanceId":"codex","model":"gpt-5.4"}))
                        .unwrap(),
                ),
                true,
                true,
            );
            Ok(())
        })
        .unwrap();
    let revision = s
        .set_prompt(&id, "restore after refusal".into(), 5)
        .unwrap();
    let handle = s.clone();
    let draft_id = id.clone();
    let result = h.run(async move {
        handle
            .submit(
                draft_id,
                revision,
                t3_client::operations::ComposerDispatchMode::Auto,
            )
            .await
    });
    assert!(
        matches!(result, Err(ClientError::Rejected { .. })),
        "{result:?}"
    );
    assert_eq!(
        c.composer_drafts().view_key(&id).prompt.as_ref(),
        "restore after refusal"
    );
    let handle = s.clone();
    let view = h
        .run(async move { handle.resolve(&Target::Draft(id)).await })
        .unwrap();
    assert!(matches!(view,NewThreadView::Draft(view) if !view.busy && view.banner.is_some()));
}

#[test]
fn draft_stream_is_current_first_and_updates_after_authoritative_edits() {
    let (mut h, _, s, _) = setup();
    let handle = s.clone();
    let id = h
        .run(async move { handle.open_project(project("project"), None, None).await })
        .unwrap();
    let mut changes = s.watch(Target::Draft(id.clone()));
    let (first, returned) = h.run(async move { (changes.next().await, changes) });
    changes = returned;
    assert!(matches!(first.as_deref(),Some(NewThreadView::Draft(view)) if view.prompt.is_empty()));
    s.set_prompt(&id, "new stream content".into(), 18).unwrap();
    let next=h.run(async move {loop {let next=changes.next().await.unwrap();if matches!(next.as_ref(),NewThreadView::Draft(view) if view.prompt=="new stream content"){break next;}}});
    assert!(matches!(next.as_ref(),NewThreadView::Draft(view) if view.cursor==18));
}

#[test]
fn a_new_draft_does_not_enable_send_for_undo_records_or_whitespace() {
    let (mut h, _, service, drafts) = setup();
    let handle = service.clone();
    let id = h
        .run(async move { handle.open_project(project("project"), None, None).await })
        .unwrap();
    for prompt in ["", " \n", "\u{feff}", "a real message"] {
        drafts.document.borrow_mut()["draftsByThreadKey"][&id] = json!({
            "prompt": prompt,
            "terminalContexts": [{"id":"undo","text":"output"}],
            "previewAnnotations": [{"id":"undo"}],
            "reviewComments": [{"id":"undo"}],
            "threadContexts": [{"contextId":"undo"}],
            "environmentContexts": [{"contextId":"undo"}],
        });
        let mut view = service.watch(Target::Draft(id.clone()));
        let view = h.run(async move { view.next().await }).unwrap();
        let NewThreadView::Draft(draft) = view.as_ref() else {
            panic!("expected the open draft");
        };
        assert_eq!(
            draft.has_content,
            prompt == "a real message",
            "prompt {prompt:?}"
        );
    }
}

#[test]
fn server_origin_carries_its_shell_model_without_a_composer_override() {
    let (mut h, _, s, d) = setup();
    let handle = s.clone();
    let id = h
        .run(async move {
            handle
                .open_project(project("other"), Some("env:t1"), None)
                .await
        })
        .unwrap();
    assert_eq!(
        d.document.borrow()["draftsByThreadKey"][&id]["modelSelectionByProvider"]["codex"]["model"],
        "gpt-5.4"
    );
}

#[test]
fn creation_navigates_only_after_accepted_delivery_and_authoritative_shell_projection() {
    for retarget in [false, true] {
        creation_projection_scenario(retarget);
    }
}
fn creation_projection_scenario(retarget: bool) {
    let (mut h, c, _, _) = setup();
    let s = c.new_threads();
    let handle = s.clone();
    let id = h
        .run(async move { handle.open_project(project("project"), None, None).await })
        .unwrap();
    let draft_id = id.clone();
    c.composer_drafts()
        .update(move |doc| {
            web_models::ModelPicks::default().set(
                doc,
                &draft_id,
                Some(
                    &serde_json::from_value(json!({"instanceId":"codex","model":"gpt-5.4"}))
                        .unwrap(),
                ),
                true,
                true,
            );
            Ok(())
        })
        .unwrap();
    let key = s.draft_key(&id).unwrap();
    let thread = key.thread.0.clone();
    let draft_id = id.clone();
    c.composer_drafts()
        .update(move |doc| {
            doc["draftThreadsByThreadKey"][&draft_id]["envMode"] = json!("worktree");
            doc["draftThreadsByThreadKey"][&draft_id]["branch"] = json!("feature");
            doc["draftThreadsByThreadKey"][&draft_id]["worktreePath"] = json!("/worktrees/pr-7");
            doc["draftThreadsByThreadKey"][&draft_id]["checkoutPullRequest"]=json!({"url":"https://github.com/acme/web/pull/7","branch":"feature","reference":"https://github.com/acme/web/pull/7"});
            Ok(())
        })
        .unwrap();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag == "orchestration.launchThread" {
            assert_eq!(
                request.payload["workspaceStrategy"]["type"],
                "existing_worktree"
            );
            assert_eq!(
                request.payload["workspaceStrategy"]["worktreePath"],
                "/worktrees/pr-7"
            );
            let projection = thread_snapshot(&thread)["projection"].clone();
            let answer =
                json!({"threadId":thread,"projection":projection,"resumed":false,"sequence":20});
            Some(t3_rpc::HandlerOutput::Unary(
                async move { t3_rpc::Exit::success(answer) }.boxed_local(),
            ))
        } else if request.tag == "orchestration.subscribeShell" {
            let mut shell = shell_snapshot(&["t1", "t2", &thread]);
            shell["snapshotSequence"] = json!(20);
            shell["threads"][2]["latestUserMessageAt"] = json!("2026-11-14T00:00:00.000Z");
            Some(t3_rpc::HandlerOutput::Stream(
                futures::stream::iter([Ok(vec![
                    json!({"kind":"snapshot","snapshot":shell}),
                    json!({"kind":"synchronized"}),
                ])])
                .chain(futures::stream::pending())
                .boxed_local(),
            ))
        } else {
            None
        }
    }));
    let revision = s
        .set_prompt(&id, "create through the real service".into(), 4)
        .unwrap();
    let send = c.messages(&key.environment).unwrap();
    let client = c.client(&key.environment).unwrap();
    let handle = s.clone();
    let draft_id = id.clone();
    let retained = c.composer_drafts();
    let original_id = id.clone();
    let result = h.run(async move {
        let operation = handle.submit(
            draft_id,
            revision,
            t3_client::operations::ComposerDispatchMode::Auto,
        );
        let project = async move {
            let mut changes = send.changes();
            let project = || {
                if retarget {
                    c.composer_drafts()
                        .update(|doc| {
                            doc["draftThreadsByThreadKey"][&id]["projectId"] = json!("other");
                            web_models::set_prompt(doc, &id, "newer draft content");
                            Ok(())
                        })
                        .unwrap();
                }
                client.reconnect().unwrap();
            };
            while changes.next().await.is_some() {
                if send.pending_messages(&key).iter().any(|m| {
                    matches!(
                        m.state,
                        t3_client::thread_views::composer::send::SendState::Accepted { .. }
                    )
                }) {
                    project();
                    break;
                }
                // Accepted rows leave pending_messages; the shell resubscription supplies final evidence.
                if !send.pending_messages(&key).is_empty() {
                    continue;
                }
                if !c.composer_drafts().view_key(&id).prompt.is_empty() {
                    continue;
                }
                project();
                break;
            }
        };
        futures::join!(operation, project).0
    });
    assert!(
        h.server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .any(|(tag, input)| tag == "orchestration.dispatchCommand"
                && input["type"] == "thread.pull-request.link"
                && input["number"] == 7)
    );
    if retarget {
        assert!(matches!(result, Err(ClientError::Cancelled)), "{result:?}");
        assert_eq!(
            retained.view_key(&original_id).prompt.as_ref(),
            "newer draft content"
        );
        assert_eq!(
            retained.document().borrow()["draftThreadsByThreadKey"][&original_id]["projectId"],
            "other"
        );
    } else {
        assert!(result.is_ok(), "{result:?}");
    }
}

type LinkEffects = Rc<RefCell<Vec<(String, Value)>>>;
type LinkHarness = (
    Harness,
    ClientRuntime<TestPlatform>,
    NewThreadRuntime<TestPlatform>,
    Rc<FakeDrafts>,
    LinkEffects,
);
fn link_setup() -> LinkHarness {
    use t3_contracts::rpc::{RpcMethod, WsSubscribeServerConfigRpc};
    let mut h = Harness::new("env");
    let drafts = Rc::new(FakeDrafts::default());
    let effects = LinkEffects::default();
    let mut shell = shell_snapshot(&["t1", "t2"]);
    shell["projects"][0]["repositoryIdentity"] = json!({"canonicalKey":"github.com/acme/web","locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://github.com/acme/web.git"}});
    let shell = Rc::new(RefCell::new(shell));
    let (updates, receiver) =
        futures::channel::mpsc::unbounded::<Result<Vec<Value>, t3_rpc::Exit>>();
    let receiver = Rc::new(RefCell::new(Some(receiver)));
    let calls = effects.clone();
    let server = h.server();
    server.state.borrow_mut().extra_methods.extend([
        ("projectClone.start", t3_rpc::CallKind::Unary),
        ("projects.ensureScratch", t3_rpc::CallKind::Unary),
        ("git.preparePullRequestThread", t3_rpc::CallKind::Unary),
        ("pullRequests.linkedThreads", t3_rpc::CallKind::Unary),
        ("projects.createNew", t3_rpc::CallKind::Unary),
        ("projects.listIgnoredFiles", t3_rpc::CallKind::Unary),
        ("projects.searchEntries", t3_rpc::CallKind::Unary),
        ("projects.searchContents", t3_rpc::CallKind::Unary),
        ("orchestration.searchThreads", t3_rpc::CallKind::Unary),
    ]);
    server.state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        let reply = |value| {
            Some(t3_rpc::HandlerOutput::Unary(
                async move { t3_rpc::Exit::success(value) }.boxed_local(),
            ))
        };
        if request.tag == WsSubscribeServerConfigRpc::TAG {
            let mut cfg = config("env");
            cfg["newProjectsRoot"] = json!("/new-projects");
            cfg["scratchWorkspaceRoot"] = json!("/scratch");
            cfg["settings"]["ghqCloneLayout"] = json!(false);
            cfg["environment"]["capabilities"]["ignoredFileListing"] = json!(true);
            cfg["environment"]["capabilities"]["ignoredFileSearch"] = json!(true);
            cfg["environment"]["capabilities"]["triage"] = json!(true);
            cfg["threadFind"] = json!(true);
            return Some(t3_rpc::HandlerOutput::Stream(
                futures::stream::iter([Ok(vec![
                    json!({"version":1,"type":"snapshot","config":cfg}),
                ])])
                .chain(futures::stream::pending())
                .boxed_local(),
            ));
        }
        if request.tag == "orchestration.subscribeShell" {
            let initial = vec![
                json!({"kind":"snapshot","snapshot":shell.borrow().clone()}),
                json!({"kind":"synchronized"}),
            ];
            let events = receiver.borrow_mut().take().expect("single link shell");
            return Some(t3_rpc::HandlerOutput::Stream(
                futures::stream::iter([Ok(initial)])
                    .chain(events)
                    .boxed_local(),
            ));
        }
        if request.tag == "pullRequests.linkedThreads" {
            return reply(json!({"threads":[]}));
        }
        if request.tag == "projects.listIgnoredFiles" {
            calls
                .borrow_mut()
                .push((request.tag.clone(), request.payload.clone()));
            let searched = request.payload["query"]
                .as_str()
                .is_some_and(|s| !s.is_empty());
            return reply(
                json!({"files": if searched {json!([{"path":"hidden.env","byteLength":33}])} else {json!([{"path":".env","byteLength":11},{"path":"cache.bin","byteLength":1048577}])},"truncated":!searched}),
            );
        }
        if matches!(
            request.tag.as_str(),
            "projectClone.start"
                | "projects.ensureScratch"
                | "projects.mutate"
                | "projects.createNew"
        ) {
            calls
                .borrow_mut()
                .push((request.tag.clone(), request.payload.clone()));
            let mut project = shell.borrow()["projects"][0].clone();
            let clone = request.tag == "projectClone.start";
            let create_new = request.tag == "projects.createNew";
            let mutate = request.tag == "projects.mutate";
            project["id"] = if create_new {
                json!("created-project")
            } else if clone || mutate {
                request.payload["projectId"].clone()
            } else {
                json!("scratch")
            };
            project["workspaceRoot"] = if create_new {
                json!("/new-projects/garden-example")
            } else if mutate {
                request.payload["workspaceRoot"].clone()
            } else if clone {
                request.payload["destinationPath"].clone()
            } else {
                json!("/scratch")
            };
            project["repositoryIdentity"] = if clone {
                json!({"canonicalKey":"github.com/acme/missing","locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://github.com/acme/missing.git"}})
            } else {
                Value::Null
            };
            if create_new {
                project["title"] = request.payload["name"].clone();
            }
            shell.borrow_mut()["projects"]
                .as_array_mut()
                .unwrap()
                .push(project.clone());
            let sequence = shell.borrow()["snapshotSequence"].as_u64().unwrap() + 1;
            shell.borrow_mut()["snapshotSequence"] = json!(sequence);
            updates
                .unbounded_send(Ok(vec![
                    json!({"kind":"snapshot","snapshot":shell.borrow().clone()}),
                    json!({"kind":"synchronized"}),
                ]))
                .unwrap();
            return reply(if create_new {
                json!({"projectId":project["id"],"workspaceRoot":project["workspaceRoot"],"commitError":"initial commit refused"})
            } else if mutate {
                let mut response = project;
                response["deletedAt"] = Value::Null;
                response
            } else if clone {
                json!({"projectId":project["id"],"cwd":project["workspaceRoot"],"remoteUrl":request.payload["remoteUrl"],"repository":null})
            } else {
                json!({"projectId":"scratch"})
            });
        }
        if request.tag == "git.preparePullRequestThread" {
            calls
                .borrow_mut()
                .push((request.tag.clone(), request.payload.clone()));
            return reply(
                json!({"pullRequest":{"number":7,"title":"Fix","url":"https://github.com/acme/web/pull/7","baseBranch":"main","headBranch":"feature","state":"open"},"branch":"feature","worktreePath":"/worktrees/pr-7","isOnPullRequestHead":true}),
            );
        }
        None
    }));
    let c = ClientRuntime::new(
        h.platform.clone(),
        ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        h.spawner(),
    );
    h.run(c.pair(PairingInput {
        pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
        ..Default::default()
    }))
    .unwrap();
    h.settle();
    c.client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: [
                "orchestration:read",
                "orchestration:operate",
                "filesystem:read",
                "filesystem:write",
                "source-control:read",
                "source-control:write",
            ]
            .map(str::to_owned)
            .into(),
        });
    let service =
        NewThreadRuntime::with_drafts(c.clone(), h.platform.clone(), Rc::default(), drafts.clone());
    (h, c, service, drafts, effects)
}
#[test]
fn repository_link_choices_clone_or_start_without_a_project_only_on_explicit_activation() {
    use t3_client::navigation::new_thread::{Destination, LinkAction};
    for action in [LinkAction::CloneRepository, LinkAction::UseWithoutProject] {
        let (mut h, _c, s, d, effects) = link_setup();
        let search = "?repo=acme/missing&prompt=Read%20the%20playbook".to_owned();
        let handle = s.clone();
        let query = search.clone();
        let view = h
            .run(async move { handle.resolve(&Target::Link(query)).await })
            .unwrap();
        assert!(
            matches!(view,NewThreadView::LinkChoice{title,choices,..} if title.key=="You don't have {name}"&&choices.len()==2&&choices.iter().all(|choice|choice.disabled_reason.is_none()))
        );
        assert!(effects.borrow().is_empty());
        let handle = s.clone();
        let result = h
            .run(async move { handle.link_action(search, action).await })
            .unwrap();
        let Some(Destination::Draft(id)) = result else {
            panic!("draft destination");
        };
        assert_eq!(d.view(&id).prompt.as_ref(), "Read the playbook");
        assert_eq!(
            effects.borrow()[0].0,
            if action == LinkAction::CloneRepository {
                "projectClone.start"
            } else {
                "projects.ensureScratch"
            }
        );
        if action == LinkAction::CloneRepository {
            assert_eq!(
                effects.borrow()[0].1["destinationPath"],
                "/new-projects/missing"
            );
        }
    }
}
#[test]
fn pull_request_link_requires_checkout_confirmation_and_carries_the_prepared_workspace() {
    use t3_client::navigation::new_thread::{Destination, LinkAction};
    let (mut h, _c, s, d, effects) = link_setup();
    let search =
        "?pr=https%3A%2F%2Fgithub.com%2Facme%2Fweb%2Fpull%2F7&prompt=Review%20this".to_owned();
    let handle = s.clone();
    let query = search.clone();
    let view = h
        .run(async move { handle.resolve(&Target::Link(query)).await })
        .unwrap();
    assert!(
        matches!(view,NewThreadView::LinkChoice{title,choices,..} if title.key=="Check out {name}?"&&choices.len()==1&&choices[0].action==LinkAction::CheckoutPullRequest&&choices[0].label.key=="Check out")
    );
    assert!(effects.borrow().is_empty());
    let handle = s.clone();
    let Some(Destination::Draft(id)) = h
        .run(async move {
            handle
                .link_action(search, LinkAction::CheckoutPullRequest)
                .await
        })
        .unwrap()
    else {
        panic!("checkout draft");
    };
    assert_eq!(d.view(&id).prompt.as_ref(), "Review this");
    assert_eq!(
        d.document.borrow()["draftThreadsByThreadKey"][&id]["worktreePath"],
        "/worktrees/pr-7"
    );
    assert_eq!(effects.borrow()[0].0, "git.preparePullRequestThread");
    assert_eq!(effects.borrow()[0].1["mode"], "worktree");
}
#[test]
fn replacing_an_existing_thread_prompt_requires_an_explicit_choice_and_retains_other_content() {
    use t3_client::navigation::new_thread::{Destination, LinkAction};
    let (mut h, c, s, d, _) = link_setup();
    let fallback = h.server().state.borrow().extra_rpc.clone();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        (request.tag=="pullRequests.linkedThreads").then(|| t3_rpc::HandlerOutput::Unary(async {t3_rpc::Exit::success(json!({"threads":[{"id":"t1","projectId":"project","title":"Existing","archivedAt":null}]}))}.boxed_local()))
            .or_else(|| fallback.as_ref().and_then(|handler| handler(request)))
    }));
    s.set_prompt("env:t1", "keep until confirmed".into(), 4)
        .unwrap();
    d.update(Box::new(|doc| {
        doc["draftsByThreadKey"]["env:t1"]["files"] = json!([{"id":"keep-file"}]);
        Ok(())
    }))
    .unwrap();
    let query =
        "?pr=https%3A%2F%2Fgithub.com%2Facme%2Fweb%2Fpull%2F7&prompt=Replace%20me".to_owned();
    let handle = s.clone();
    let search = query.clone();
    let view = h
        .run(async move { handle.resolve(&Target::Link(search)).await })
        .unwrap();
    assert!(
        matches!(&view,NewThreadView::LinkChoice{choices,..} if choices[0].action==LinkAction::ReplaceDraft),
        "{view:?}"
    );
    assert_eq!(d.view("env:t1").prompt.as_ref(), "keep until confirmed");
    let handle = s.clone();
    assert!(
        matches!(h.run(async move{handle.link_action(query,LinkAction::ReplaceDraft).await}).unwrap(),Some(Destination::Thread(key)) if key.thread.0=="t1")
    );
    assert_eq!(d.view("env:t1").prompt.as_ref(), "Replace me");
    assert_eq!(
        d.document.borrow()["draftsByThreadKey"]["env:t1"]["files"][0]["id"],
        "keep-file"
    );
    assert!(
        c.pending_messages(&t3_client::types::ThreadKey {
            environment: environment("env"),
            thread: thread("t1")
        })
        .is_empty()
    );
}

#[test]
fn link_clone_rechecks_revoked_permissions_and_retains_the_choice_for_retry() {
    use t3_client::navigation::new_thread::LinkAction;
    let (mut h, c, s, _, effects) = link_setup();
    let query = "?repo=acme/missing&prompt=Read%20this".to_owned();
    let service = s.clone();
    let search = query.clone();
    h.run(async move { service.resolve(&Target::Link(search)).await })
        .unwrap();
    c.client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read".to_owned()].into(),
        });
    let service = s.clone();
    let search = query.clone();
    let error = h
        .run(async move {
            service
                .link_action(search, LinkAction::CloneRepository)
                .await
        })
        .unwrap_err();
    assert!(
        matches!(error, ClientError::PermissionDenied { .. }),
        "{error:?}"
    );
    assert!(effects.borrow().is_empty());
    let view = h
        .run(async move { s.resolve(&Target::Link(query)).await })
        .unwrap();
    assert!(matches!(view, NewThreadView::LinkChoice { choices, .. }
        if choices.len() == 2 && choices.iter().all(|choice| choice.disabled_reason.is_none())));
}

#[test]
fn pending_checkout_disables_reentry_and_cancellation_restores_the_source_choice() {
    use t3_client::navigation::new_thread::LinkAction;
    let (mut h, _, s, _, _) = link_setup();
    let query = "?pr=https%3A%2F%2Fgithub.com%2Facme%2Fweb%2Fpull%2F7".to_owned();
    let service = s.clone();
    let search = query.clone();
    h.run(async move { service.resolve(&Target::Link(search)).await })
        .unwrap();
    let calls = Rc::new(Cell::new(0));
    let recorded = calls.clone();
    let (started, waiting) = futures::channel::oneshot::channel();
    let started = RefCell::new(Some(started));
    let fallback = h.server().state.borrow().extra_rpc.clone();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        (request.tag == "git.preparePullRequestThread")
            .then(|| {
                recorded.set(recorded.get() + 1);
                started.borrow_mut().take().unwrap().send(()).unwrap();
                t3_rpc::HandlerOutput::Unary(futures::future::pending().boxed_local())
            })
            .or_else(|| fallback.as_ref().and_then(|handler| handler(request)))
    }));
    let service = s.clone();
    h.run(async move {
        let operation = service.link_action(query.clone(), LinkAction::CheckoutPullRequest);
        let check = async {
            waiting.await.unwrap();
            let view = service.resolve(&Target::Link(query.clone())).await.unwrap();
            assert!(matches!(view, NewThreadView::LinkChoice { choices, .. }
                if choices[0].label.key == "Checking out..." && choices[0].disabled_reason.is_some()));
            assert!(matches!(service.link_action(query.clone(), LinkAction::CheckoutPullRequest).await,
                Err(ClientError::Cancelled)));
        };
        futures::pin_mut!(operation, check);
        if let futures::future::Either::Right((result, _)) = futures::future::select(check, operation).await {
            panic!("checkout completed before the pending reply: {result:?}");
        }
    });
    assert_eq!(calls.get(), 1);
    let view = h
        .run(async move {
            s.resolve(&Target::Link(
                "?pr=https%3A%2F%2Fgithub.com%2Facme%2Fweb%2Fpull%2F7".into(),
            ))
            .await
        })
        .unwrap();
    assert!(matches!(view, NewThreadView::LinkChoice { choices, .. }
        if choices[0].label.key == "Check out" && choices[0].disabled_reason.is_none()));
}

#[test]
fn add_project_reuses_a_project_and_creates_local_or_new_projects_from_real_projections() {
    use t3_client::navigation::{new_thread::Destination, project_flow::Step};
    for mode in ["existing", "local", "new"] {
        let (mut h, c, _, _, effects) = link_setup();
        let session = c.add_project();
        let service = session.clone();
        let view = h.run(async move { service.resolve().await });
        assert_eq!(view.step, Step::Sources);
        let service = session.clone();
        let selection = if mode == "new" { "new" } else { "local" };
        assert!(
            h.run(async move { service.select_item(selection).await })
                .unwrap()
                .is_none()
        );
        let path = match mode {
            "existing" => "/workspace/project/",
            "local" => "/workspace/fresh",
            _ => "Garden Example",
        };
        session.set_query(path.into()).unwrap();
        let service = session.clone();
        let view = h.run(async move { service.resolve().await });
        assert!(view.can_submit, "{view:?}");
        assert!(!view.can_pick_folder);
        let service = session.clone();
        let result = h
            .run(async move { service.submit(view.revision).await })
            .unwrap()
            .unwrap();
        if mode == "existing" {
            assert!(matches!(result, Destination::Thread(_)));
            assert!(effects.borrow().is_empty());
        } else {
            let Destination::Draft(id) = result else {
                panic!("created project must open a client draft")
            };
            let document = c.composer_drafts().document();
            let document = document.borrow();
            let project = document["draftThreadsByThreadKey"][&id]["projectId"]
                .as_str()
                .unwrap();
            assert!(
                c.store()
                    .shared_shell(&environment("env"))
                    .unwrap()
                    .projects
                    .iter()
                    .any(|p| p.id.0 == project)
            );
            assert_eq!(
                effects.borrow()[0].0,
                if mode == "new" {
                    "projects.createNew"
                } else {
                    "projects.mutate"
                }
            );
            if mode == "new" {
                assert!(
                    session
                        .notices()
                        .iter()
                        .any(|n| n.warning && n.description.contains("initial commit refused"))
                );
            }
        }
    }
}

#[test]
fn add_project_rejects_stale_or_denied_submissions_and_retains_input() {
    let (mut h, c, _, _, effects) = link_setup();
    let session = c.add_project();
    let service = session.clone();
    h.run(async move { service.resolve().await });
    let service = session.clone();
    h.run(async move { service.select_item("local").await })
        .unwrap();
    session.set_query("/workspace/first".into()).unwrap();
    let service = session.clone();
    let view = h.run(async move { service.resolve().await });
    session.set_query("/workspace/kept".into()).unwrap();
    let service = session.clone();
    assert!(matches!(
        h.run(async move { service.submit(view.revision).await }),
        Err(ClientError::Cancelled)
    ));
    c.client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into()].into(),
        });
    let service = session.clone();
    let view = h.run(async move { service.resolve().await });
    let service = session.clone();
    let result = h.run(async move { service.submit(view.revision).await });
    assert!(
        matches!(result, Err(ClientError::PermissionDenied { .. })),
        "{result:?}"
    );
    assert!(effects.borrow().is_empty());
    let service = session.clone();
    let view = h.run(async move { service.resolve().await });
    assert_eq!(view.query, "/workspace/kept");
    assert!(view.error.is_some());
}

#[test]
fn clone_step_stays_open_then_accepted_start_completes_and_retains_background_work() {
    use t3_client::navigation::project_flow::Step;
    let (mut h, c, _, _, effects) = link_setup();
    let session = c.add_project();
    let service = session.clone();
    h.run(async move { service.resolve().await });
    let service = session.clone();
    h.run(async move { service.select_item("source:url").await })
        .unwrap();
    session
        .set_query("https://github.com/acme/other.git".into())
        .unwrap();
    let service = session.clone();
    let view = h.run(async move { service.resolve().await });
    let mut completion = session.completed();
    let service = session.clone();
    assert!(
        h.run(async move { service.submit(view.revision).await })
            .unwrap()
            .is_none()
    );
    assert!(completion.next().now_or_never().is_none());
    let service = session.clone();
    let view = h.run(async move { service.resolve().await });
    assert_eq!(view.step, Step::CloneDestination);
    assert!(view.query.ends_with("other"));
    let service = session.clone();
    assert!(
        h.run(async move { service.submit(view.revision).await })
            .unwrap()
            .is_none()
    );
    assert_eq!(h.run(async move { completion.next().await }), Some(()));
    drop(session);
    h.settle();
    assert_eq!(
        effects
            .borrow()
            .iter()
            .filter(|(tag, _)| tag == "projectClone.start")
            .count(),
        1
    );
    let id = effects
        .borrow()
        .iter()
        .find(|(tag, _)| tag == "projectClone.start")
        .unwrap()
        .1["projectId"]
        .clone();
    assert!(
        c.composer_drafts().document().borrow()["draftThreadsByThreadKey"]
            .as_object()
            .unwrap()
            .values()
            .any(|d| d["projectId"] == id)
    );
}

#[test]
fn ignored_file_search_preserves_offscreen_selection_and_denied_reads_are_visible() {
    for denied in [false, true] {
        let (mut h, c, _, _, effects) = link_setup();
        if denied {
            c.client(&environment("env"))
                .unwrap()
                .session()
                .unwrap()
                .update_grants(t3_client::permissions::SessionGrants {
                    valid: true,
                    scopes: ["orchestration:read".into()].into(),
                });
        }
        let session = c.ignored_files(project("project"));
        let mut views = session.watch();
        let initial = h
            .run(async move {
                let view = views.next().await.unwrap();
                (view, views)
            })
            .0;
        assert!(if denied {
            initial.error.is_some()
        } else {
            initial.loading
        });
        let mut views = session.watch();
        let (view, mut views) = h.run(async move {
            loop {
                let view = views.next().await.unwrap();
                if !view.loading {
                    break (view, views);
                }
            }
        });
        if denied {
            assert!(view.error.is_some());
            assert!(
                effects
                    .borrow()
                    .iter()
                    .all(|(tag, _)| tag != "projects.listIgnoredFiles")
            );
            continue;
        }
        assert_eq!(view.selected_count, 1);
        assert_eq!(view.selected_bytes, 11);
        assert!(view.files[1].disabled);
        assert!(session.toggle_file("cache.bin", true).is_err());
        session.set_query("hidden".into()).unwrap();
        let (done, ready) = futures::channel::oneshot::channel();
        h.spawn(async move {
            while let Some(view) = views.next().await {
                if view
                    .files
                    .iter()
                    .any(|file| file.file.path.0 == "hidden.env")
                {
                    done.send(view).unwrap();
                    break;
                }
            }
        });
        h.settle();
        h.advance(250);
        let found = h.run(async move { ready.await.unwrap() });
        assert_eq!(found.selected_count, 1);
        session.toggle_file("hidden.env", true).unwrap();
        assert_eq!(
            session
                .selected()
                .iter()
                .map(|f| f.byte_length)
                .sum::<u64>(),
            44
        );
        session.set_query(String::new()).unwrap();
        let restored = session.snapshot();
        assert_eq!(restored.selected_count, 2);
        assert_eq!(restored.selected_bytes, 44);
        assert!(restored.files[0].selected);
        assert_eq!(
            effects
                .borrow()
                .iter()
                .filter(|(tag, _)| tag == "projects.listIgnoredFiles")
                .count(),
            2
        );
    }
}

#[test]
fn new_project_folder_names_match_the_typescript_path_cases() {
    use t3_client::navigation::project_flow::new_project_folder_name;
    for (name, expected) in [
        ("Pinball Stats", "pinball-stats"),
        ("  Café & Crème!  ", "cafe-creme"),
        ("../../etc", "etc"),
        ("🎱🎱", "project"),
        ("Con", "con-project"),
        ("LPT1", "lpt1-project"),
        ("console", "console"),
    ] {
        assert_eq!(new_project_folder_name(name), expected);
    }
    assert_eq!(
        new_project_folder_name(&format!("{} b", "a".repeat(63))),
        "a".repeat(63)
    );
}

#[test]
fn prompt_link_replays_follow_platform_entry_keys_when_back_then_push_reuses_an_index() {
    use t3_client::navigation::{AppUrlSnapshot, RoutePolicy};
    let (mut h, _, service, _, _) = link_setup();
    let raw = "?repo=acme/missing&prompt=Read%20this&entry_key=untrusted".to_owned();
    let snapshot = |key: Option<&str>| AppUrlSnapshot {
        path: format!("/new{raw}"),
        history_index: 1,
        entry_key: key.map(str::to_owned),
        can_go_back: true,
        can_go_forward: false,
        policy: Some(RoutePolicy::default()),
    };
    let first = snapshot(Some("platform-first"));
    let pushed = snapshot(Some("platform-next"));
    assert_eq!(first.history_index, pushed.history_index);
    assert_ne!(first.entry_identity(), pushed.entry_identity());
    let mut watch = service.watch_link(raw.clone(), first.entry_identity());
    let (view, watch) = h.run(async move { (watch.next().await.unwrap(), watch) });
    assert!(matches!(view.as_ref(), NewThreadView::LinkChoice { .. }));
    drop(watch);
    let mut revisit = service.watch_link(raw.clone(), first.entry_identity());
    let (view, mut revisit) = h.run(async move { (revisit.next().await.unwrap(), revisit) });
    assert!(matches!(view.as_ref(), NewThreadView::LinkOpened));
    let retry = service.clone();
    let query = raw.clone();
    h.run(async move { retry.retry(Target::Link(query)).await })
        .unwrap();
    let view = h.run(async move { revisit.next().await.unwrap() });
    assert!(matches!(view.as_ref(), NewThreadView::LinkChoice { .. }));
    let mut fresh = service.watch_link(raw.clone(), pushed.entry_identity());
    let view = h.run(async move { fresh.next().await.unwrap() });
    assert!(matches!(view.as_ref(), NewThreadView::LinkChoice { .. }));
    let fallback = snapshot(None);
    assert_eq!(fallback.entry_identity(), "index:1");
    assert_ne!(fallback.entry_identity(), first.entry_identity());
    let mut old_platform = service.watch_link(raw.clone(), fallback.entry_identity());
    h.run(async move { old_platform.next().await.unwrap() });
    let mut same_index = service.watch_link(raw, fallback.entry_identity());
    assert!(matches!(
        h.run(async move { same_index.next().await.unwrap() })
            .as_ref(),
        NewThreadView::LinkOpened
    ));
}

#[test]
fn clone_repository_identity_matches_git_remote_and_azure_source_cases() {
    use t3_client::navigation::project_flow::repository_key;
    for (raw, expected) in [
        (" git@GitHub.com:Acme/Web.git ", "github.com/acme/web"),
        ("https://github.com/acme/web.git/", "github.com/acme/web"),
        (
            "ssh://git@github.com:2222/acme/web.git",
            "github.com/acme/web",
        ),
        (
            "https://gitlab.com/team/nested/web.git",
            "gitlab.com/team/nested/web",
        ),
        (
            "git@ssh.dev.azure.com:v3/Acme/Tools/Web",
            "dev.azure.com/acme/tools/_git/web",
        ),
        (
            "git@vs-ssh.visualstudio.com:v3/Acme/Tools/Web",
            "acme.visualstudio.com/tools/_git/web",
        ),
        ("C:/work/web", "c:/work/web"),
    ] {
        assert_eq!(repository_key(raw), expected, "{raw}");
    }
}

#[test]
fn palette_workspace_commands_require_mounted_capabilities() {
    use t3_client::navigation::{
        Route,
        palette_service::{Action, HostCommand},
    };

    let (mut h, client, _, _, _) = link_setup();
    let palette = client.palette();
    let listed = |id: &str| {
        palette
            .catalogue()
            .groups
            .iter()
            .flat_map(|group| &group.items)
            .find(|item| item.value == id)
            .cloned()
    };
    for (command, value) in [
        (HostCommand::Triage, "action:triage"),
        (HostCommand::UseInAnotherApp, "action:use-in-another-app"),
        (HostCommand::FocusNext, "action:workspace-focus:1"),
        (HostCommand::FocusPrevious, "action:workspace-focus:-1"),
    ] {
        assert!(
            listed(value).is_none(),
            "{value} hidden without the handler"
        );
        palette.set_host_command_available(command.clone(), true);
        let item = listed(value).expect("active capability offers the entry");
        assert!(!item.disabled);
        if command == HostCommand::Triage {
            let palette = palette.clone();
            assert!(matches!(
                h.run(async move { palette.activate(&item).await }),
                Ok(Action::Host { environment: Some(id), .. }) if id == environment("env")
            ));
        }
        palette.set_host_command_available(command, false);
        assert!(listed(value).is_none());
    }

    client
        .client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read"].map(str::to_owned).into(),
        });
    palette.set_host_command_available(HostCommand::Triage, true);
    assert!(
        listed("action:triage").is_none(),
        "triage requires operate permission"
    );

    palette.set_host_command_available(HostCommand::FindBrowser, true);
    assert!(listed("find-in-browser-page").is_none());
    palette.set_route(Route::Thread(t3_client::types::ThreadKey {
        environment: environment("env"),
        thread: t3_client::types::ThreadId("t1".into()),
    }));
    assert!(listed("find-in-browser-page").is_some());
    palette.set_host_command_available(HostCommand::FindBrowser, false);
    assert!(listed("find-in-browser-page").is_none());
}

#[test]
fn palette_catalogue_uses_scoped_projects_and_rechecks_action_availability() {
    use t3_client::navigation::{
        Route,
        palette_service::{Action, HostCommand},
    };
    use t3_client::view_logic::shell::palette_files::PaletteSearchClient;
    let (mut h, c, _, _, _) = link_setup();
    let palette = c.palette();
    palette.set_route(Route::Thread(t3_client::types::ThreadKey {
        environment: environment("env"),
        thread: t3_client::types::ThreadId("t1".into()),
    }));
    assert_eq!(palette.catalogue().projects.len(), 1);
    let mut targets = palette.watch_target();
    assert!(
        h.run(async move { targets.next().await.unwrap() })
            .is_some()
    );
    palette.set_host_commands([HostCommand::FindThread].into());
    let item = palette
        .catalogue()
        .groups
        .iter()
        .flat_map(|g| g.items.clone())
        .find(|i| i.value == "find-current-thread")
        .unwrap();
    let service = palette.clone();
    let chosen = item.clone();
    assert!(matches!(
        h.run(async move { service.activate(&chosen).await }),
        Ok(Action::Host {
            command: HostCommand::FindThread,
            ..
        })
    ));
    palette.set_host_commands(Default::default());
    let service = palette.clone();
    assert!(matches!(
        h.run(async move { service.activate(&item).await }),
        Err(ClientError::Cancelled)
    ));
    let drafts = c.composer_drafts();
    let loading = drafts.clone();
    h.run(async move { loading.load().await }).unwrap();
    drafts
        .update(|doc| {
            doc["draftsByThreadKey"]["env:t1"]["interactionMode"] = json!("plan");
            Ok(())
        })
        .unwrap();
    let service = palette.clone();
    let project = palette.catalogue().projects[0].clone();
    let Action::Navigate(Route::Draft(id)) = h
        .run(async move { service.activate(&project).await })
        .unwrap()
    else {
        panic!("project opens a draft");
    };
    assert_eq!(
        drafts.document().borrow()["draftThreadsByThreadKey"][&id]["interactionMode"],
        "plan"
    );
    let usage = palette.filter(">usage", None, &[]);
    assert!(
        usage
            .iter()
            .flat_map(|g| &g.items)
            .any(|i| i.value == "action:usage")
    );
}

#[test]
fn palette_search_debounces_queries_and_revocation_clears_results() {
    use t3_client::navigation::Route;
    use t3_client::view_logic::shell::palette_files::{PaletteSearchClient, SearchOptions};
    let (mut h, c, _, _, effects) = link_setup();
    let palette = c.palette();
    palette.set_route(Route::Thread(t3_client::types::ThreadKey {
        environment: environment("env"),
        thread: t3_client::types::ThreadId("t1".into()),
    }));
    let target = palette.search_target().unwrap();
    let previous = h.server().state.borrow().extra_rpc.clone().unwrap();
    let calls = effects.clone();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        let answer = match request.tag.as_str() {
            "projects.searchEntries" => {
                json!({"entries":[{"path":"src/main.rs","kind":"file"}],"truncated":false})
            }
            "projects.searchContents" => {
                json!({"matches":[{"path":"src/main.rs","lineNumber":3,"lineContent":"x[","matchRanges":[{"start":1,"end":2}]}],"truncated":true,"regexFallbackError":"invalid expression"})
            }
            _ => return previous(request),
        };
        calls
            .borrow_mut()
            .push((request.tag.clone(), request.payload.clone()));
        Some(t3_rpc::HandlerOutput::Unary(
            async move { t3_rpc::Exit::success(answer) }.boxed_local(),
        ))
    }));
    let mut files = palette.files(target.clone(), "  src  ".into());
    let (initial, mut files) = h.run(async move { (files.next().await.unwrap(), files) });
    assert!(initial.pending);
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        while let Some(view) = files.next().await {
            if !view.pending {
                assert!(done.send((view, files)).is_ok());
                break;
            }
        }
    });
    h.settle();
    assert!(
        !effects
            .borrow()
            .iter()
            .any(|(tag, _)| tag == "projects.searchEntries")
    );
    h.advance(250);
    let (view, mut files) = h.run(async move { ready.await.unwrap() });
    assert!(view.error.is_none(), "{:?}", view.error);
    assert_eq!(view.entries.len(), 1);
    assert_eq!(view.matched_query, "src");
    assert!(palette.can_open(&target));
    let mut content = palette.contents(
        target.clone(),
        " [ ".into(),
        SearchOptions {
            use_regex: true,
            ..Default::default()
        },
    );
    let (initial, mut content) = h.run(async move { (content.next().await.unwrap(), content) });
    assert!(initial.pending);
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        while let Some(view) = content.next().await {
            if !view.pending {
                done.send(view).unwrap();
                break;
            }
        }
    });
    h.settle();
    h.advance(250);
    let content = h.run(async move { ready.await.unwrap() });
    assert!(content.error.is_none(), "{:?}", content.error);
    assert!(content.invalid_regex && content.truncated);
    assert_eq!(content.matches.len(), 1);
    let input = effects
        .borrow()
        .iter()
        .find(|(tag, _)| tag == "projects.searchContents")
        .unwrap()
        .1
        .clone();
    assert_eq!(input["query"], " [ ");
    assert_eq!(input["limit"], 500);
    c.client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into()].into(),
        });
    assert!(!palette.can_open(&target));
    palette.set_host_commands(Default::default());
    let denied = h.run(async move {
        loop {
            let view = files.next().await.unwrap();
            if view.error.is_some() {
                break view;
            }
        }
    });
    assert!(denied.entries.is_empty());
    c.client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["orchestration:read".into(), "filesystem:read".into()].into(),
        });
    let previous = h.server().state.borrow().extra_rpc.clone().unwrap();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != "projects.searchEntries" {
            return previous(request);
        }
        Some(t3_rpc::HandlerOutput::Unary(
            async { t3_rpc::Exit::die("Unknown request tag: projects.searchEntries") }
                .boxed_local(),
        ))
    }));
    let mut missing = palette.files(target, "not-served".into());
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        while let Some(view) = missing.next().await {
            if !view.pending {
                done.send(view).unwrap();
                break;
            }
        }
    });
    h.settle();
    h.advance(250);
    let failure = h.run(async move { ready.await.unwrap() });
    assert!(failure.entries.is_empty());
    assert!(failure.error.as_deref().unwrap().contains("does not serve"));
}

#[test]
fn palette_message_search_uses_cjk_token_policy_and_server_snippets() {
    let (mut h, c, _, _, effects) = link_setup();
    let previous = h.server().state.borrow().extra_rpc.clone().unwrap();
    let calls = effects.clone();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != "orchestration.searchThreads" {
            return previous(request);
        }
        calls
            .borrow_mut()
            .push((request.tag.clone(), request.payload.clone()));
        let value = json!({"matches":[{"threadId":"t2","projectId":"project","source":"assistant","snippet":"漢字 explanation","messageCreatedAt":"2026-06-20T00:00:00.000Z","quality":0.9,"hits":2}]});
        Some(t3_rpc::HandlerOutput::Unary(
            async move { t3_rpc::Exit::success(value) }.boxed_local(),
        ))
    }));
    let palette = c.palette();
    let request = palette.clone();
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        done.send(request.message_matches("漢字").await).unwrap();
    });
    h.settle();
    assert!(
        !effects
            .borrow()
            .iter()
            .any(|(tag, _)| tag == "orchestration.searchThreads")
    );
    h.advance(250);
    let results = h.run(async move { ready.await.unwrap() }).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].description.as_deref(), Some("漢字 explanation"));
    assert_eq!(
        results[0].thread.as_ref().unwrap().environment,
        environment("env")
    );
    assert_eq!(
        effects
            .borrow()
            .iter()
            .find(|(tag, _)| tag == "orchestration.searchThreads")
            .unwrap()
            .1["query"],
        "漢字"
    );
    let previous = h.server().state.borrow().extra_rpc.clone().unwrap();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != "orchestration.searchThreads" {
            return previous(request);
        }
        Some(t3_rpc::HandlerOutput::Unary(
            async { t3_rpc::Exit::die("Unknown request tag: orchestration.searchThreads") }
                .boxed_local(),
        ))
    }));
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        done.send(palette.message_matches("漢字").await).unwrap();
    });
    h.settle();
    h.advance(250);
    assert!(
        h.run(async move { ready.await.unwrap() })
            .unwrap()
            .is_empty()
    );
}

fn palette_shell(
    c: &ClientRuntime<TestPlatform>,
    rows: &[(&str, &str, bool)],
    older: bool,
) -> Vec<Value> {
    let ids = rows.iter().map(|(id, ..)| *id).collect::<Vec<_>>();
    let mut shell = shell_snapshot(&ids);
    if older {
        shell["olderSettled"] = json!({"before":NOW,"asOfSequence":1,"counts":[]});
    }
    for (row, (_, title, archived)) in shell["threads"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(rows)
    {
        row["title"] = json!(title);
        if *archived {
            row["archivedAt"] = json!(NOW);
        }
    }
    let threads = shell["threads"].as_array().unwrap().clone();
    palette_shell_events(c, vec![json!({"kind":"snapshot","snapshot":shell})]);
    threads
}

fn palette_shell_events(c: &ClientRuntime<TestPlatform>, events: Vec<Value>) {
    let id = environment("env");
    let session = c.store().snapshot().environments[&id].session;
    assert_eq!(
        c.store()
            .apply_shell(&id, session, serde_json::from_value(json!(events)).unwrap()),
        t3_client::types::SyncAction::Applied,
    );
}

fn palette_search_reply(h: &Harness, ids: &[&str], threads: Vec<Value>) {
    let matches = ids.iter().enumerate().map(|(i, id)| json!({
        "threadId": id, "projectId":"project", "source":"assistant",
        "snippet":"Matched message", "messageCreatedAt": NOW, "quality": 1.0, "hits": ids.len() - i,
    })).collect::<Vec<_>>();
    let reply = json!({"matches":matches,"threads":threads,"snapshotSequence":1});
    let previous = h.server().state.borrow().extra_rpc.clone().unwrap();
    h.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != "orchestration.searchThreads" {
            return previous(request);
        }
        Some(t3_rpc::HandlerOutput::Unary(
            futures::future::ready(t3_rpc::Exit::success(reply.clone())).boxed_local(),
        ))
    }));
}

fn palette_group_ids<'a>(groups: &'a [Group], group: &str) -> Vec<&'a str> {
    groups
        .iter()
        .filter(|g| g.value == group)
        .flat_map(|g| &g.items)
        .map(|item| item.thread.as_ref().unwrap().thread.0.as_str())
        .collect()
}

type PaletteWatch = LocalBoxStream<'static, Result<Rc<Vec<Group>>, ClientError>>;

fn palette_watch_results(
    h: &mut Harness,
    mut watch: PaletteWatch,
    until: impl Fn(&[Group]) -> bool + 'static,
) -> (Rc<Vec<Group>>, PaletteWatch) {
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move {
        while let Some(groups) = watch.next().await {
            let groups = groups.unwrap();
            if until(&groups) {
                assert!(done.send((groups, watch)).is_ok());
                break;
            }
        }
    });
    h.settle();
    h.advance(250);
    h.run(async move { ready.await.unwrap() })
}

fn palette_message_results(
    h: &mut Harness,
    c: &ClientRuntime<TestPlatform>,
    query: &'static str,
) -> Vec<Item> {
    let palette = c.palette();
    let (done, ready) = futures::channel::oneshot::channel();
    h.spawn(async move { done.send(palette.message_matches(query).await).unwrap() });
    h.settle();
    h.advance(250);
    h.run(async move { ready.await.unwrap().unwrap() })
}

#[test]
fn palette_recent_threads_exclude_the_open_thread_before_taking_twelve() {
    use t3_client::{navigation::Route, types::ThreadKey};
    let (_, c, ..) = link_setup();
    let ids = (0..13).map(|i| format!("t{i:02}")).collect::<Vec<_>>();
    let rows = ids
        .iter()
        .map(|id| (id.as_str(), "Alpha", false))
        .collect::<Vec<_>>();
    palette_shell(&c, &rows, false);
    let palette = c.palette();
    palette.set_route(Route::Thread(ThreadKey {
        environment: environment("env"),
        thread: thread("t12"),
    }));
    assert_eq!(
        palette_group_ids(&palette.filter("", None, &[]), "recent-threads"),
        ids[..12]
            .iter()
            .rev()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    let typed = palette.filter("alpha", None, &[]);
    assert_eq!(
        palette_group_ids(&typed, "threads-search").last(),
        Some(&"t12")
    );
}

#[test]
fn palette_message_search_excludes_archived_and_removed_reply_threads() {
    let (mut h, c, ..) = link_setup();
    let rows = palette_shell(
        &c,
        &[
            ("live", "Beta", false),
            ("archived", "Alpha", true),
            ("removed", "Alpha", false),
        ],
        true,
    );
    palette_shell_events(
        &c,
        vec![
            json!({"kind":"thread.removed","sequence":2,"location":"active","threadId":"removed"}),
        ],
    );
    palette_search_reply(
        &h,
        &["archived", "removed", "live"],
        vec![rows[1].clone(), rows[2].clone()],
    );
    let matches = palette_message_results(&mut h, &c, "alpha");
    assert_eq!(
        matches
            .iter()
            .map(|item| item.thread.as_ref().unwrap().thread.0.as_str())
            .collect::<Vec<_>>(),
        ["live"]
    );
}

#[test]
fn palette_cached_message_results_recheck_archives_and_removals_before_display_and_activation() {
    let (mut h, c, ..) = link_setup();
    let older = palette_shell(&c, &[("old", "Alpha older", false)], true).remove(0);
    let mut rows = palette_shell(
        &c,
        &[
            ("archived", "Beta", false),
            ("removed", "Beta", false),
            ("live", "Beta", false),
        ],
        true,
    );
    palette_search_reply(&h, &["archived", "removed", "live"], vec![older]);
    let palette = c.palette();
    let (first, mut watch) =
        palette_watch_results(&mut h, palette.watch("alpha".into()), |groups| {
            palette_group_ids(groups, "threads-messages").contains(&"live")
        });
    assert_eq!(palette_group_ids(&first, "threads-search"), ["old"]);
    assert_eq!(
        palette_group_ids(&first, "threads-messages"),
        ["archived", "removed", "live"]
    );
    rows[0]["archivedAt"] = json!(NOW);
    palette_shell_events(
        &c,
        vec![
            json!({"kind":"thread.updated","sequence":2,"location":"archive","thread":rows[0]}),
            json!({"kind":"thread.removed","sequence":3,"location":"active","threadId":"removed"}),
            json!({"kind":"thread.removed","sequence":4,"location":"active","threadId":"old"}),
        ],
    );
    let updated = h.run(async move { watch.next().await.unwrap().unwrap() });
    let stale = first
        .iter()
        .flat_map(|g| &g.items)
        .filter(|item| {
            item.thread
                .as_ref()
                .is_some_and(|key| key.thread.0 != "live")
        })
        .cloned()
        .collect::<Vec<_>>();
    let activation = h.run(async move {
        futures::future::join_all(stale.iter().map(|item| async {
            matches!(palette.activate(item).await, Err(ClientError::Cancelled))
        }))
        .await
    });
    assert_eq!(
        (
            palette_group_ids(&updated, "threads-search"),
            palette_group_ids(&updated, "threads-messages"),
            activation
        ),
        (vec![], vec!["live"], vec![true; 3]),
    );
}

#[test]
fn palette_folded_query_routes_older_titles_and_excludes_capped_titles_from_messages() {
    let (mut h, c, ..) = link_setup();
    let older = palette_shell(
        &c,
        &[
            ("older-title", "Alpha", false),
            ("older-both", "Alpha", false),
        ],
        true,
    );
    let ids = (0..20).map(|i| format!("title{i:02}")).collect::<Vec<_>>();
    let rows = ids
        .iter()
        .map(|id| (id.as_str(), "Alpha extension", false))
        .chain([("message", "Beta", false)])
        .collect::<Vec<_>>();
    palette_shell(&c, &rows, true);
    palette_search_reply(&h, &["older-both", "title00", "message"], older);
    let matches = palette_message_results(&mut h, &c, "  \"ÁLPHA\"  ");
    let groups = c.palette().filter("  \"ÁLPHA\"  ", None, &matches);
    let titles = palette_group_ids(&groups, "threads-search");
    assert_eq!(titles.len(), 20);
    assert!(
        titles.contains(&"older-title") && titles.contains(&"older-both"),
        "{titles:?}"
    );
    assert!(!titles.contains(&"title00"), "{titles:?}");
    assert_eq!(palette_group_ids(&groups, "threads-messages"), ["message"]);
}

#[test]
fn palette_older_titles_use_the_same_typo_fallback_as_shell_titles() {
    let (mut h, c, ..) = link_setup();
    let older = palette_shell(&c, &[("older", "Alpha", false)], true);
    palette_shell(&c, &[("live", "Alpha", false)], true);
    palette_search_reply(&h, &[], older);
    let matches = palette_message_results(&mut h, &c, "alpah");
    let groups = c.palette().filter("alpah", None, &matches);
    let mut titles = palette_group_ids(&groups, "threads-search");
    titles.sort_unstable();
    assert_eq!(titles, ["live", "older"]);
}

#[test]
fn palette_caps_ranked_message_matches_at_ten() {
    let (mut h, c, ..) = link_setup();
    let ids = (0..12)
        .map(|i| format!("message{i:02}"))
        .collect::<Vec<_>>();
    let rows = ids
        .iter()
        .map(|id| (id.as_str(), "Beta", false))
        .collect::<Vec<_>>();
    palette_shell(&c, &rows, false);
    palette_search_reply(
        &h,
        &ids.iter().map(String::as_str).collect::<Vec<_>>(),
        vec![],
    );
    let matches = palette_message_results(&mut h, &c, "alpha");
    assert_eq!(
        palette_group_ids(
            &c.palette().filter("alpha", None, &matches),
            "threads-messages"
        ),
        ids[..10].iter().map(String::as_str).collect::<Vec<_>>()
    );
}

type DraftLaunchResult = Result<t3_client::types::ThreadKey, ClientError>;
type HeldDiscard = Rc<RefCell<Option<futures::channel::oneshot::Receiver<()>>>>;

struct WorktreeDraft {
    host: Harness,
    client: ClientRuntime<TestPlatform>,
    drafts: NewThreadRuntime<TestPlatform>,
    id: String,
    key: t3_client::types::ThreadKey,
    selected: Rc<Cell<bool>>,
    requests: Rc<RefCell<Vec<(String, Value)>>>,
    frames: futures::channel::mpsc::UnboundedSender<Value>,
    cancel_result: Option<futures::channel::oneshot::Sender<Value>>,
    discard_ack: Rc<Cell<bool>>,
    pending_discard: HeldDiscard,
    result: Rc<RefCell<Option<DraftLaunchResult>>>,
}

#[derive(Clone, Copy)]
enum LocalLaunchReply {
    Valid,
    Invalid,
    Rejected,
    Pending,
}

impl WorktreeDraft {
    fn start() -> Self {
        Self::with_local_reply(LocalLaunchReply::Valid)
    }

    fn with_local_reply(local_reply: LocalLaunchReply) -> Self {
        Self::with_replies(local_reply, None)
    }

    fn with_replies(
        local_reply: LocalLaunchReply,
        original_reply: Option<futures::channel::oneshot::Receiver<Value>>,
    ) -> Self {
        use t3_client::operations::ComposerDispatchMode;
        let (mut host, client, _, _) = setup();
        let drafts = client.new_threads();
        let open = drafts.clone();
        let id = host
            .run(async move { open.open_project(project("project"), None, None).await })
            .unwrap();
        let key = drafts.draft_key(&id).unwrap();
        let draft_id = id.clone();
        client
            .composer_drafts()
            .update(move |doc| {
                web_models::ModelPicks::default().set(
                    doc,
                    &draft_id,
                    Some(
                        &serde_json::from_value(json!({"instanceId":"codex","model":"gpt-5.4"}))
                            .unwrap(),
                    ),
                    true,
                    true,
                );
                let session = &mut doc["draftThreadsByThreadKey"][draft_id];
                session["envMode"] = json!("worktree");
                session["branch"] = json!("main");
                session["startFromOrigin"] = json!(true);
                Ok(())
            })
            .unwrap();
        let revision = drafts.set_prompt(&id, "run this once".into(), 8).unwrap();
        let (frames, updates) = futures::channel::mpsc::unbounded();
        let updates = RefCell::new(Some(updates));
        let (cancel_result, cancel_reply) = futures::channel::oneshot::channel();
        let cancel_reply = RefCell::new(Some(cancel_reply));
        let requests = Rc::new(RefCell::new(Vec::new()));
        let recorded = requests.clone();
        let original_reply = RefCell::new(original_reply);
        let discard_ack = Rc::new(Cell::new(true));
        let acknowledge_discard = discard_ack.clone();
        let pending_discard = HeldDiscard::default();
        let discard = pending_discard.clone();
        host.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
            use t3_rpc::{Exit, HandlerOutput};
            let payload = &request.payload;
            let output = match request.tag.as_str() {
                "subscribeWorktreeSetup" => {
                    HandlerOutput::Stream(updates.borrow_mut().take().map_or_else(
                        || futures::stream::pending().boxed_local(),
                        |updates| updates.map(|frame| Ok(vec![frame])).boxed_local(),
                    ))
                }
                "orchestration.launchThread" => {
                    let thread = payload["threadId"].as_str().unwrap();
                    let reply = if payload["workspaceStrategy"]["type"] == "root" {
                        local_reply
                    } else {
                        LocalLaunchReply::Valid
                    };
                    let original_reply = if payload["workspaceStrategy"]["type"] == "worktree" {
                        original_reply.borrow_mut().take()
                    } else {
                        None
                    };
                    let reply = match reply {
                        LocalLaunchReply::Valid if original_reply.is_some() => {
                            async move { Exit::success(original_reply.unwrap().await.unwrap()) }
                                .boxed_local()
                        }
                        LocalLaunchReply::Valid => {
                            let answer = json!({"threadId":thread,"projection":thread_snapshot(thread)["projection"],
                                "resumed":false,"sequence":20});
                            futures::future::ready(Exit::success(answer)).boxed_local()
                        }
                        LocalLaunchReply::Invalid => {
                            futures::future::ready(Exit::success(json!({}))).boxed_local()
                        }
                        LocalLaunchReply::Rejected => {
                            let error = json!({"_tag":"OrchestrationV2ThreadLaunchError",
                                "commandId":payload["commandId"],"projectId":"project","message":"could not read projection"});
                            futures::future::ready(Exit::fail(error)).boxed_local()
                        }
                        LocalLaunchReply::Pending => futures::future::pending().boxed_local(),
                    };
                    HandlerOutput::Unary(reply)
                }
                "orchestration.dispatchCommand" if payload["type"] == "thread.delete" => {
                    let mut reply = json!({"sequence":21});
                    if acknowledge_discard.get() {
                        reply["discardedUnstartedDraft"] = true.into();
                    }
                    let held = discard.borrow_mut().take();
                    HandlerOutput::Unary(
                        async move {
                            if let Some(held) = held {
                                held.await.expect("release discard acknowledgement");
                            }
                            Exit::success(reply)
                        }
                        .boxed_local(),
                    )
                }
                "worktreeSetup.cancel" => {
                    let reply = cancel_reply
                        .borrow_mut()
                        .take()
                        .expect("one cancel request");
                    HandlerOutput::Unary(
                        async move { Exit::success(reply.await.unwrap()) }.boxed_local(),
                    )
                }
                _ => return None,
            };
            recorded
                .borrow_mut()
                .push((request.tag.clone(), payload.clone()));
            Some(output)
        }));
        let selected = Rc::new(Cell::new(true));
        let selection = selected.clone();
        let service = drafts.clone();
        let draft = id.clone();
        let result = Rc::new(RefCell::new(None));
        let outcome = result.clone();
        host.spawn(async move {
            *outcome.borrow_mut() = Some(
                service
                    .submit_selected(
                        draft,
                        revision,
                        ComposerDispatchMode::Auto,
                        Rc::new(move || selection.get()),
                    )
                    .await,
            );
        });
        host.settle();
        let mut this = Self {
            host,
            client,
            drafts,
            id,
            key,
            selected,
            requests,
            frames,
            cancel_result: Some(cancel_result),
            discard_ack,
            pending_discard,
            result,
        };
        this.frame("running", 2, false);
        this
    }

    fn frame(&mut self, phase: &str, sequence: u64, handed_off: bool) {
        self.frame_for(&self.key.thread.0.clone(), phase, sequence, handed_off);
    }

    fn frame_for(&mut self, thread: &str, phase: &str, sequence: u64, handed_off: bool) {
        self.frames.unbounded_send(json!({
            "threadId":thread,"phase":phase,"startedAt":"2026-10-26T12:00:00.000Z",
            "endedAt":null,"branch":"t3/test","baseRef":"main","worktreePath":null,"setupScript":null,
            "stages":[{"id":"agent","status":if handed_off {"done"} else {"pending"},
                "startedAt":null,"endedAt":null,"percent":null,"detail":null,"tail":[]}],
            "error":if phase == "failed" {Some("Fetch authentication failed")} else {None},
            "sequence":sequence
        })).unwrap();
        self.host.settle();
    }

    fn view(&mut self) -> Option<DraftSetupView> {
        self.draft_view().setup.clone()
    }

    fn draft_view(&mut self) -> Rc<t3_client::navigation::new_thread::DraftView> {
        let drafts = self.drafts.clone();
        let target = Target::Draft(self.id.clone());
        match self
            .host
            .run(async move { drafts.resolve(&target).await })
            .unwrap()
        {
            NewThreadView::Draft(view) => view,
            other => panic!("expected a draft, got {other:?}"),
        }
    }

    fn publish_shell(&mut self, thread: &str) {
        let env = &self.key.environment;
        let generation = self.client.store().snapshot().environments[env].session;
        self.client.store().update_shell(env, generation, |shell| {
            let mut value = shell_snapshot(&[thread]);
            value["threads"][0]["latestUserMessageAt"] = json!("2026-10-26T12:00:01.000Z");
            shell.snapshot = Some(Rc::new(serde_json::from_value(value).unwrap()));
            true
        });
        self.host.settle();
    }

    fn work_locally(
        &self,
        view: &DraftSetupView,
    ) -> impl std::future::Future<Output = Result<(), ClientError>> + 'static {
        let drafts = self.drafts.clone();
        let id = self.id.clone();
        let snapshot = view.snapshot.clone();
        async move {
            drafts
                .act_on_draft_setup(id, snapshot, DraftSetupAction::WorkLocally)
                .await
        }
    }

    fn hold_discard(&self) -> futures::channel::oneshot::Sender<()> {
        let (release, held) = futures::channel::oneshot::channel();
        self.pending_discard.borrow_mut().replace(held);
        release
    }

    fn retry(&mut self) -> Rc<RefCell<Option<DraftLaunchResult>>> {
        let revision = self.draft_view().revision;
        let service = self.drafts.clone();
        let id = self.id.clone();
        let result = Rc::new(RefCell::new(None));
        let outcome = result.clone();
        self.host.spawn(async move {
            *outcome.borrow_mut() = Some(
                service
                    .submit(
                        id,
                        revision,
                        t3_client::operations::ComposerDispatchMode::Auto,
                    )
                    .await,
            );
        });
        self.host.settle();
        result
    }

    fn reply_cancel(&mut self, cancelled: Value) {
        self.cancel_result.take().unwrap().send(cancelled).unwrap();
        self.host.settle();
    }

    fn requests(&self, method: &str) -> Vec<Value> {
        self.requests
            .borrow()
            .iter()
            .filter(|(tag, _)| tag == method)
            .map(|(_, input)| input.clone())
            .collect()
    }
}

#[test]
fn draft_progress_precedes_promotion_and_retains_setup_failure() {
    let mut h = WorktreeDraft::start();
    assert_eq!(
        h.requests("subscribeWorktreeSetup"),
        [json!({"threadId":h.key.thread})]
    );
    assert!(h.view().unwrap().can_cancel);
    h.publish_shell(&h.key.thread.0.clone());
    assert!(
        h.result.borrow().is_none(),
        "a shell echo can precede handoff"
    );
    h.frame_for("previous-thread", "failed", 100, false);
    h.frame("failed", 1, false);
    assert_eq!(h.view().unwrap().snapshot.sequence, 2);
    h.frame("failed", 3, false);
    assert_eq!(
        h.view().unwrap().snapshot.error.as_deref(),
        Some("Fetch authentication failed")
    );
    assert!(!h.view().unwrap().can_cancel);
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::Rejected { .. }))
    ));
    assert_eq!(
        h.client.composer_drafts().view_key(&h.id).prompt.as_ref(),
        "run this once"
    );
}

#[test]
fn work_locally_waits_for_confirmed_pre_handoff_cancellation_and_sends_once() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    h.frame("running", 3, false);
    let stale = h.work_locally(&view);
    let result = Rc::new(RefCell::new(None));
    let outcome = result.clone();
    h.host
        .spawn(async move { *outcome.borrow_mut() = Some(stale.await) });
    h.host.settle();
    assert!(
        h.requests("worktreeSetup.cancel").is_empty(),
        "a superseded frame cannot cancel"
    );
    assert!(matches!(
        &*result.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    let duplicate = h.work_locally(&view);
    h.host.run(duplicate).expect("a repeated press is ignored");
    assert_eq!(
        h.requests("worktreeSetup.cancel"),
        [json!({"threadId":h.key.thread})]
    );
    h.frame("cancelled", 4, false);
    assert_eq!(
        h.requests("orchestration.launchThread").len(),
        1,
        "terminal frame cannot authorize a resend"
    );
    h.reply_cancel(json!({"cancelled":true}));
    let launches = h.requests("orchestration.launchThread");
    assert_eq!(launches.len(), 2);
    let calls = h.requests.borrow();
    let discard = calls
        .iter()
        .position(|(tag, value)| {
            tag == "orchestration.dispatchCommand"
                && value["type"] == "thread.delete"
                && value["threadId"] == h.key.thread.0
                && value["onlyIfUnused"] == true
                && value["onlyIfUnstartedMessageId"] == launches[0]["initialMessage"]["messageId"]
        })
        .unwrap();
    let local = calls
        .iter()
        .position(|(tag, value)| {
            tag == "orchestration.launchThread" && value["workspaceStrategy"]["type"] == "root"
        })
        .unwrap();
    assert!(discard < local);
    drop(calls);
    assert_eq!(launches[0]["workspaceStrategy"]["type"], "worktree");
    assert_eq!(launches[1]["workspaceStrategy"], json!({"type":"root"}));
    assert_eq!(launches[1]["initialMessage"]["text"], "run this once");
    assert_ne!(launches[0]["threadId"], launches[1]["threadId"]);
    assert_ne!(launches[0]["commandId"], launches[1]["commandId"]);
    h.publish_shell(launches[1]["threadId"].as_str().unwrap());
    assert!(
        matches!(&*h.result.borrow(), Some(Ok(key)) if key.thread.0 == launches[1]["threadId"])
    );
}

#[test]
fn draft_fallback_refuses_declined_unknown_and_post_handoff_cancellation() {
    for (reply, phase, handed_off) in [
        (json!({"cancelled":false}), "cancelled", false),
        (json!({}), "cancelled", false),
        (json!({"cancelled":true}), "cancelled", true),
        (json!({"cancelled":true}), "failed", false),
    ] {
        let mut h = WorktreeDraft::start();
        let view = h.view().unwrap();
        let action = h.work_locally(&view);
        let result = Rc::new(RefCell::new(None));
        let outcome = result.clone();
        h.host
            .spawn(async move { *outcome.borrow_mut() = Some(action.await) });
        h.host.settle();
        h.reply_cancel(reply.clone());
        if reply.get("cancelled").is_none() {
            assert!(matches!(
                &*result.borrow(),
                Some(Err(ClientError::DeliveryUnknown))
            ));
            assert!(!h.view().unwrap().can_cancel);
        }
        h.frame(phase, 3, handed_off);
        assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    }
}

#[test]
fn draft_setup_cannot_cross_selection_thread_machine_or_session() {
    for changed in ["selection", "thread", "machine", "session"] {
        let mut h = WorktreeDraft::start();
        let view = h.view().unwrap();
        let action = h.work_locally(&view);
        let result = Rc::new(RefCell::new(None));
        let outcome = result.clone();
        h.host
            .spawn(async move { *outcome.borrow_mut() = Some(action.await) });
        h.host.settle();
        let id = h.id.clone();
        match changed {
            "selection" => h.selected.set(false),
            "session" => {
                let client = h.client.clone();
                let environment = h.key.environment.clone();
                let drafts = h.drafts.clone();
                h.host.run(async move {
                    // The store can install the next generation before the old socket closes.
                    client.store().begin_session(environment);
                    let view = drafts.resolve(&Target::Draft(id)).await.unwrap();
                    assert!(
                        matches!(view, NewThreadView::Draft(view) if view.setup.is_none()),
                        "the replaced store session hides its old frame immediately"
                    );
                });
            }
            changed => {
                h.client
                    .composer_drafts()
                    .update(move |doc| {
                        let field = if changed == "thread" {
                            "threadId"
                        } else {
                            "environmentId"
                        };
                        doc["draftThreadsByThreadKey"][id][field] = json!("replacement");
                        Ok(())
                    })
                    .unwrap();
            }
        }
        assert!(h.view().is_none(), "{changed} must hide the old frame");
        if changed == "session" {
            assert!(
                h.cancel_result
                    .take()
                    .unwrap()
                    .send(json!({"cancelled":true}))
                    .is_err()
            );
            assert!(matches!(
                &*result.borrow(),
                Some(Err(ClientError::DeliveryUnknown))
            ));
        } else {
            h.reply_cancel(json!({"cancelled":true}));
            assert!(
                matches!(&*result.borrow(), Some(Err(ClientError::SessionChanged))),
                "{changed}"
            );
        }
        let stale = h.work_locally(&view);
        assert!(matches!(
            h.host.run(stale),
            Err(ClientError::SessionChanged)
        ));
        assert_eq!(
            h.requests("orchestration.launchThread").len(),
            1,
            "{changed}"
        );
    }
}

#[test]
fn a_cancel_refused_before_the_wire_reports_session_changed() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    h.client
        .client(&h.key.environment)
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: false,
            scopes: ["orchestration:read".into()].into(),
        });
    let action = h.work_locally(&view);
    assert!(matches!(
        h.host.run(action),
        Err(ClientError::SessionChanged)
    ));
    assert!(h.requests("worktreeSetup.cancel").is_empty());
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
}

#[test]
fn changing_the_draft_while_cancellation_is_pending_keeps_the_edit_unsent() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.drafts
        .set_prompt(&h.id, "the newer edit".into(), 0)
        .unwrap();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(
        h.client.composer_drafts().view_key(&h.id).prompt.as_ref(),
        "the newer edit"
    );
}

#[test]
fn draft_promotes_after_setup_hands_off_and_the_shell_confirms_the_thread() {
    let mut h = WorktreeDraft::start();
    h.frame("running", 3, true);
    assert!(!h.view().unwrap().can_cancel);
    assert!(h.result.borrow().is_none());
    h.publish_shell(&h.key.thread.0.clone());
    assert!(matches!(&*h.result.borrow(), Some(Ok(key)) if key == &h.key));
}

#[test]
fn unconfirmed_local_launch_is_never_replayed() {
    for reply in [LocalLaunchReply::Invalid, LocalLaunchReply::Rejected] {
        let mut h = WorktreeDraft::with_local_reply(reply);
        let view = h.view().unwrap();
        let action = h.work_locally(&view);
        h.host.spawn(async move { action.await.unwrap() });
        h.host.settle();
        h.reply_cancel(json!({"cancelled":true}));
        h.frame("cancelled", 3, false);
        assert!(matches!(
            &*h.result.borrow(),
            Some(Err(ClientError::DeliveryUnknown))
        ));
        assert_eq!(h.requests("orchestration.launchThread").len(), 2);
        h.host.advance(8_000);
        assert_eq!(h.requests("orchestration.launchThread").len(), 2);
    }
}

#[test]
fn a_local_launch_written_before_reconnect_keeps_its_uncertain_delivery() {
    let mut h = WorktreeDraft::with_local_reply(LocalLaunchReply::Pending);
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert_eq!(h.requests("orchestration.launchThread").len(), 2);
    assert!(h.result.borrow().is_none());
    h.client
        .client(&h.key.environment)
        .unwrap()
        .reconnect()
        .unwrap();
    h.host.settle();
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
    h.host.advance(8_000);
    assert_eq!(h.requests("orchestration.launchThread").len(), 2);
}

#[test]
fn a_local_retry_in_the_outbox_cannot_dispatch_after_leaving_the_draft() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    let send = h.client.messages(&h.key.environment).unwrap();
    // Pause the composer worker independently of the authenticated tracker connection.
    send.disconnect();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    let local_key = h.drafts.draft_key(&h.id).unwrap();
    assert_ne!(local_key, h.key);
    assert_eq!(h.client.pending_messages(&local_key).len(), 1);
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    h.selected.set(false);
    let snapshot = h.client.store().snapshot();
    let environment = &snapshot.environments[&local_key.environment];
    let endpoint = h
        .client
        .client(&local_key.environment)
        .unwrap()
        .session()
        .unwrap();
    send.connect(
        environment.session,
        Rc::new(endpoint),
        environment.config.clone().unwrap(),
    )
    .unwrap();
    h.host.settle();
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    h.selected.set(true);
    let draft = h.draft_view();
    assert!(
        draft.editable && !draft.busy,
        "an unsent retry can be sent again"
    );
    assert_eq!(draft.prompt, "run this once");
    assert!(draft.setup.is_none());
    assert!(h.client.composer_drafts().document().borrow()["draftThreadsByThreadKey"][&h.id]
        ["rustWorktreeDraftSubmission"].is_null());
}

#[test]
fn restarting_the_composer_worker_does_not_replay_an_unconfirmed_local_launch() {
    let mut h = WorktreeDraft::with_local_reply(LocalLaunchReply::Pending);
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert_eq!(h.requests("orchestration.launchThread").len(), 2);
    let send = h.client.messages(&h.key.environment).unwrap();
    send.disconnect();
    h.host.settle();
    let snapshot = h.client.store().snapshot();
    let environment = &snapshot.environments[&h.key.environment];
    let endpoint = h
        .client
        .client(&h.key.environment)
        .unwrap()
        .session()
        .unwrap();
    send.connect(
        environment.session,
        Rc::new(endpoint),
        environment.config.clone().unwrap(),
    )
    .unwrap();
    h.host.settle();
    assert_eq!(h.requests("orchestration.launchThread").len(), 2);
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
}

#[test]
fn draft_cancel_restores_the_composer_without_requesting_the_local_fallback() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let service = h.drafts.clone();
    let draft = h.id.clone();
    h.host.spawn(async move {
        service
            .act_on_draft_setup(draft, view.snapshot, DraftSetupAction::Cancel)
            .await
            .unwrap();
    });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(
        h.client.composer_drafts().view_key(&h.id).prompt.as_ref(),
        "run this once"
    );
}

fn abandoned_setup_exit(exit: &str) {
    let (send_reply, receive_reply) = futures::channel::oneshot::channel();
    let mut h = WorktreeDraft::with_replies(
        LocalLaunchReply::Valid,
        matches!(exit, "unknown reply" | "eof before reply").then_some(receive_reply),
    );
    assert!(h.view().unwrap().can_cancel);
    match exit {
        "deselected" => {
            h.selected.set(false);
            h.frame("running", 3, false);
            h.selected.set(true);
            assert!(matches!(
                &*h.result.borrow(),
                Some(Err(ClientError::SessionChanged))
            ));
        }
        "eof" | "eof before reply" => {
            h.frames.close_channel();
            h.host.settle();
        }
        "decode error" => {
            h.frames.unbounded_send(json!({"invalid":true})).unwrap();
            h.host.settle();
        }
        _ => {
            send_reply.send(json!({"invalid":true})).unwrap();
            h.host.settle();
        }
    }
    if exit != "deselected" {
        assert!(
            matches!(&*h.result.borrow(), Some(Err(ClientError::DeliveryUnknown))),
            "{exit}"
        );
    }
    let launches = h.requests("orchestration.launchThread");
    assert_eq!(
        h.client.composer_drafts().document().borrow()["draftThreadsByThreadKey"][&h.id]["rustWorktreeDraftSubmission"]
            ["message"],
        launches[0]["initialMessage"]["messageId"],
        "{exit} must keep the durable send fence"
    );
    h.publish_shell(&h.key.thread.0.clone());
    let view = h.draft_view();
    assert!(view.setup.is_none(), "{exit} must remove the running card");
    assert!(
        view.busy && !view.editable,
        "{exit} must fence the possible send"
    );
    assert_eq!(view.prompt, "run this once", "{exit}");
    assert_eq!(
        view.banner.as_deref(),
        Some(ClientError::DeliveryUnknown.to_string().as_str())
    );
    assert!(h.client.composer_drafts().document().borrow()["draftThreadsByThreadKey"][&h.id]
            ["promotedTo"].is_null());
    assert_eq!(launches.len(), 1);
}
#[test]
fn deselected_setup_retires_its_card_without_promoting() {
    abandoned_setup_exit("deselected");
}

#[test]
fn ended_setup_stream_retires_its_card_without_promoting() {
    abandoned_setup_exit("eof");
}

#[test]
fn ended_setup_stream_still_fences_a_launch_waiting_for_its_reply() {
    abandoned_setup_exit("eof before reply");
}

#[test]
fn setup_stream_error_retires_its_card_without_promoting() {
    abandoned_setup_exit("decode error");
}

#[test]
fn uncertain_launch_retires_its_card_without_promoting() {
    abandoned_setup_exit("unknown reply");
}

#[test]
fn replacing_a_draft_requires_an_explicit_discard_acknowledgement() {
    let mut h = WorktreeDraft::start();
    h.discard_ack.set(false);
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
    assert_eq!(h.requests("orchestration.dispatchCommand").len(), 1);
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(h.drafts.draft_key(&h.id), Some(h.key.clone()));
    assert_eq!(h.draft_view().prompt, "run this once");
}

#[test]
fn an_unsettled_draft_submission_refuses_even_a_direct_retry() {
    let mut h = WorktreeDraft::start();
    h.frames.close_channel();
    h.host.settle();
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
    assert_eq!(
        h.client.composer_drafts().document().borrow()["draftThreadsByThreadKey"][&h.id]["rustWorktreeDraftSubmission"]
            ["settled"],
        false
    );
    let outcome = h.retry();
    assert!(
        matches!(&*outcome.borrow(), Some(Err(ClientError::InvalidPayload(message)))
        if message == "This draft is already being sent.")
    );
    assert!(h.requests("orchestration.dispatchCommand").is_empty());
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(h.draft_view().prompt, "run this once");
}

#[test]
fn editing_while_a_retry_discards_the_original_prevents_a_second_launch() {
    let mut h = WorktreeDraft::start();
    h.frame("failed", 3, false);
    let discard = h.hold_discard();
    let outcome = h.retry();
    assert_eq!(h.requests("orchestration.dispatchCommand").len(), 1);
    assert!(outcome.borrow().is_none());
    h.drafts.set_prompt(&h.id, "new intent".into(), 10).unwrap();
    discard.send(()).unwrap();
    h.host.settle();
    assert!(matches!(
        &*outcome.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    assert_ne!(h.drafts.draft_key(&h.id), Some(h.key.clone()));
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(h.draft_view().prompt, "new intent");
}

#[test]
fn editing_after_requesting_work_locally_prevents_discarding_the_original() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    assert_eq!(h.requests("worktreeSetup.cancel").len(), 1);
    h.reply_cancel(json!({"cancelled":true}));
    h.drafts.set_prompt(&h.id, "new intent".into(), 10).unwrap();
    h.frame("cancelled", 3, false);
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    assert!(h.requests("orchestration.dispatchCommand").is_empty());
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(h.draft_view().prompt, "new intent");
}

#[test]
fn editing_while_work_locally_discards_the_original_prevents_local_launch() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let discard = h.hold_discard();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    h.frame("cancelled", 3, false);
    assert_eq!(h.requests("orchestration.dispatchCommand").len(), 1);
    assert!(h.result.borrow().is_none());
    h.drafts.set_prompt(&h.id, "new intent".into(), 10).unwrap();
    discard.send(()).unwrap();
    h.host.settle();
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::SessionChanged))
    ));
    assert_ne!(h.drafts.draft_key(&h.id), Some(h.key.clone()));
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
    assert_eq!(h.draft_view().prompt, "new intent");
}

#[test]
fn setup_stream_error_after_handoff_exits_without_waiting_for_the_shell() {
    let mut h = WorktreeDraft::start();
    h.frame("done", 3, true);
    assert!(h.result.borrow().is_none(), "still waiting for the shell");
    h.frames.unbounded_send(json!({"invalid":true})).unwrap();
    h.host.settle();
    assert!(matches!(
        &*h.result.borrow(),
        Some(Err(ClientError::DeliveryUnknown))
    ));
    assert!(h.draft_view().setup.is_none());
}

#[test]
fn retry_after_failed_setup_discards_the_original_before_launch() {
    let mut h = WorktreeDraft::start();
    h.frame("failed", 3, false);
    let revision = h
        .drafts
        .set_prompt(&h.id, "edited retry".into(), 0)
        .unwrap();
    let drafts = h.drafts.clone();
    let id = h.id.clone();
    h.host.spawn(async move {
        let _ = drafts
            .submit(
                id,
                revision,
                t3_client::operations::ComposerDispatchMode::Auto,
            )
            .await;
    });
    h.host.settle();
    let launches = h.requests("orchestration.launchThread");
    assert_eq!(launches.len(), 2);
    let discards = h.requests("orchestration.dispatchCommand");
    assert_eq!(discards.len(), 1);
    assert_eq!(
        discards[0]["onlyIfUnstartedMessageId"],
        launches[0]["initialMessage"]["messageId"]
    );
    assert_eq!(launches[1]["initialMessage"]["text"], "edited retry");
}

#[test]
fn repeated_work_locally_after_the_cancel_reply_is_silent() {
    let mut h = WorktreeDraft::start();
    let view = h.view().unwrap();
    let action = h.work_locally(&view);
    h.host.spawn(async move { action.await.unwrap() });
    h.host.settle();
    h.reply_cancel(json!({"cancelled":true}));
    let repeated = h.work_locally(&view);
    h.host
        .run(repeated)
        .expect("the tracker has not settled yet");
    assert_eq!(h.requests("worktreeSetup.cancel").len(), 1);
    assert_eq!(h.requests("orchestration.launchThread").len(), 1);
}
