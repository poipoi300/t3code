use std::{cell::RefCell, rc::Rc};

use futures::{
    FutureExt, StreamExt, channel::mpsc, future::LocalBoxFuture, stream::LocalBoxStream,
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, WAIT};
use serde_json::{Value, json};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    persistence::Record,
    platform::{Storage, StorageArea, StorageKey, StorageWrite},
    testing::{CallKind, environment},
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::shell::{
        diff_state::{DiffStore, STORAGE_KEY},
        navigation::Direction,
    },
};
use t3_contracts::{base_schemas::RunId, orchestration_v2::OrchestrationV2CreationSource};

use crate::{
    i18n::{Text, t},
    runtime::{Rt, host::Choice, tasks::TaskOwner},
    state::{
        nav::navigator,
        url::{
            Location, RoutePolicy, UrlChange, UrlChangeKind, UrlClient, UrlRequest, UrlSnapshot,
            UrlState,
        },
    },
};

const STATUS: &str = "subscribeVcsStatus";
const PREVIEW: &str = "review.getDiffPreview";
const REFS: &str = "vcs.listRefs";
const CHECKPOINT: &str = "orchestration.getFullThreadDiff";
const BASE: &str = "/env/thread?filter=one%20two#anchor";
const DIFF: &str = "/env/thread?filter=one%20two&diff=true#anchor";
const THREAD: &str = "/env/thread";
const OTHER: &str = "/env/other";
const MISSING: &str = "/env/gone?diff=true";
const SCOPE: &str = "role:button[Diff scope: Latest turn]";
const NO_REPO: &str = "Turn diffs are unavailable because this project is not a git repository.";
const HEADER: &str = "role:button[Collapse src/source.rs]";
const AT: &str = "2026-11-30T12:00:00.000Z";

struct History {
    entries: Signal<(Vec<String>, usize)>,
    updates: mpsc::UnboundedSender<UrlChange>,
    keyed: bool,
    receiver: RefCell<Option<mpsc::UnboundedReceiver<UrlChange>>>,
}

impl History {
    fn new(paths: Vec<String>, index: usize, keyed: bool) -> Self {
        let (updates, receiver) = mpsc::unbounded();
        Self {
            entries: signal((paths, index)),
            updates,
            keyed,
            receiver: RefCell::new(Some(receiver)),
        }
    }

    fn snapshot(&self) -> UrlSnapshot {
        self.entries.with_untracked(|(paths, index)| UrlSnapshot {
            path: paths[*index].clone(),
            history_index: *index as u64,
            entry_key: self.keyed.then(|| format!("{index}:{}", paths[*index])),
            can_go_back: *index > 0,
            can_go_forward: *index + 1 < paths.len(),
            policy: Some(RoutePolicy::for_client(true)),
        })
    }
}

impl UrlClient for History {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
        self.watch_changes()
            .map(|change| change.snapshot)
            .boxed_local()
    }

    fn watch_changes(&self) -> LocalBoxStream<'static, UrlChange> {
        futures::stream::iter([UrlChange {
            snapshot: self.snapshot(),
            kind: UrlChangeKind::Current,
        }])
        .chain(
            self.receiver
                .borrow_mut()
                .take()
                .expect("one history observer"),
        )
        .boxed_local()
    }

    fn navigate(&self, request: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
        let (mut paths, mut index) = self.entries.get_untracked();
        let kind = match request {
            UrlRequest::Go(delta) => {
                let next = isize::try_from(delta)
                    .ok()
                    .and_then(|delta| index.checked_add_signed(delta))
                    .filter(|&next| next != index && next < paths.len());
                let Some(next) = next else {
                    return futures::future::ready(Ok(())).boxed_local();
                };
                index = next;
                UrlChangeKind::Traverse
            }
            UrlRequest::Push(path) => {
                paths.truncate(index + 1);
                paths.push(path);
                index += 1;
                UrlChangeKind::Push
            }
            UrlRequest::Replace(path) => {
                paths[index] = path;
                UrlChangeKind::Replace
            }
            other => panic!("unexpected history request {other:?}"),
        };
        self.entries.set((paths, index));
        self.updates
            .unbounded_send(UrlChange {
                snapshot: self.snapshot(),
                kind,
            })
            .expect("live history");
        futures::future::ready(Ok(())).boxed_local()
    }
}

fn status(is_repo: bool) -> Value {
    json!({"_tag":"localUpdated","local":{
        "isRepo":is_repo,"hasPrimaryRemote":false,"isDefaultRef":false,
        "refName":is_repo.then_some("worktree"), "hasWorkingTreeChanges":false,
        "workingTree":{"files":[],"insertions":0,"deletions":0}
    }})
}

fn patch(added: &str) -> Value {
    json!({"fromTurnCount":0,"toTurnCount":1,"threadId":"thread","diff":format!(
        "diff --git a/src/source.rs b/src/source.rs\n@@ -1 +1 @@\n-before_source\n+{added}\ndiff --git a/src/source.test.ts b/src/source.test.ts\n@@ -1 +1 @@\n-before_test\n+after_test\n"
    )})
}

const TOOL_DETAILS: &str = "orchestration.getTurnItem";
const TOOL_PATH: &str = "/env/thread?tool-fixture";
const FAILED_TOOL_PATH: &str = "/env/thread?failed-tool-fixture";
static TOOL_UI: std::sync::Mutex<()> = std::sync::Mutex::new(());
const TOOL_TRUNCATED: &str = "This preview exceeds the size limit. Changes shown are incomplete.";

fn file_edit(id: &str, name: &str) -> Value {
    json!({
        "type":"file_change","id":id,"threadId":"thread","runId":null,"nodeId":"node",
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":0,"status":"completed","title":null,"startedAt":null,"completedAt":null,
        "updatedAt":AT,"fileName":name,"additions":1,"deletions":1,
        "changes":[{"operation":"update","path":name}]
    })
}

struct ToolFixtureBackend {
    client: ClientRuntime<environment::EnvironmentPlatform>,
    reads: Rc<std::cell::Cell<u32>>,
    rejected: Stored<Option<futures::channel::oneshot::Receiver<()>>>,
}

impl crate::runtime::backend::Backend for ToolFixtureBackend {
    fn pair(
        &self,
        input: t3_client::connection::PairingInput,
    ) -> futures::future::LocalBoxFuture<
        'static,
        Result<EnvironmentId, t3_client::connection::ConnectionFailure>,
    > {
        self.client.pair(input)
    }

    fn environments(&self) -> Vec<crate::runtime::backend::EnvironmentEntry> {
        self.client.environments()
    }

    fn changes(&self) -> LocalBoxStream<'static, ()> {
        crate::runtime::backend::Backend::changes(&self.client)
    }

    fn open_thread(&self, key: &ThreadKey) {
        crate::runtime::backend::Backend::open_thread(&self.client, key);
    }

    fn close_thread(&self, key: &ThreadKey) {
        crate::runtime::backend::Backend::close_thread(&self.client, key);
    }

    fn send_message(
        &self,
        key: &ThreadKey,
        text: String,
    ) -> futures::future::LocalBoxFuture<'static, Result<(), crate::runtime::backend::SendError>>
    {
        crate::runtime::backend::Backend::send_message(&self.client, key, text)
    }

    fn file_change_detail(
        &self,
        key: ThreadKey,
        input: t3_contracts::orchestration_v2::OrchestrationV2GetTurnItemInput,
    ) -> Option<
        futures::future::LocalBoxFuture<
            'static,
            Result<
                Option<t3_contracts::orchestration_v2::TurnItemFileChange>,
                t3_client::ClientError,
            >,
        >,
    > {
        self.reads.set(self.reads.get() + 1);
        if let Some(rejected) = self.rejected.replace(None) {
            return Some(
                async move {
                    rejected.await.expect("deferred failure");
                    Err(t3_client::ClientError::InvalidPayload(
                        "Recorded tool unavailable".into(),
                    ))
                }
                .boxed_local(),
            );
        }
        crate::runtime::backend::Backend::file_change_detail(&self.client, key, input)
    }
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    paths: Vec<String>,
    index: usize,
    keyed: bool,
    git_unavailable: bool,
    git_features: bool,
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let owner = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
    let server = environment::FakeEnvironment::new("env", spawner.clone());
    let mut shell =
        environment::shell(&[("thread", "Diff history thread"), ("other", "Other thread")]);
    shell["threads"][0]["worktreePath"] = json!("/workspace/worktree");
    server.set_shell(shell);
    let mut projection =
        environment::projection("thread", "Diff history thread", json!([]), json!([]));
    projection["thread"]["worktreePath"] = json!("/workspace/worktree");
    projection["checkpoints"] = json!([{"id":"checkpoint","scopeId":"scope","threadId":"thread",
        "nodeId":"node","runId":"run","parentCheckpointId":null,"ordinalWithinScope":1,
        "appRunOrdinal":1,"ref":"ref","status":"ready","capturedAt":AT,"files":[]}]);
    let fail_tool = props.paths.iter().any(|path| path == FAILED_TOOL_PATH);
    let tool_mode = fail_tool || props.paths.iter().any(|path| path == TOOL_PATH);
    let tool_reply = stored(None);
    if tool_mode {
        let item = file_edit("tool-edit", "src/tool-edit.rs");
        projection["turnItems"] = json!([item]);
        projection["visibleTurnItems"] = json!([{
            "position":0,"visibility":"local","sourceThreadId":"thread",
            "sourceItemId":"tool-edit","item":item
        }]);
        server.register(TOOL_DETAILS, CallKind::Unary);
        tool_reply.replace(Some(server.defer_reply(TOOL_DETAILS)));
    }
    server.set_thread("thread", projection);
    server.set_thread(
        "other",
        environment::projection("other", "Other thread", json!([]), json!([])),
    );
    server.set_permissions(&["orchestration:read", "filesystem:read"]);
    server.register(STATUS, CallKind::Stream);
    if props.git_features {
        server.register(REFS, CallKind::Unary);
        server.register(PREVIEW, CallKind::Unary);
    }
    let git_preview = stored(None);
    let updates = if props.git_unavailable {
        for _ in 0..2 {
            server.reply(
                STATUS,
                Err(json!({"_tag":"GitManagerError","operation":STATUS,
                "cwd":"/workspace/worktree","detail":"Git executable not found"})),
            );
        }
        let preview = "review.getDiffPreview";
        server.register(preview, CallKind::Unary);
        git_preview.replace(Some(server.defer_reply(preview)));
        None
    } else {
        let updates = server.stream_updates(STATUS);
        updates.unbounded_send(status(true)).expect("git stream");
        Some(updates)
    };
    let removed = updates.clone();
    server.register(CHECKPOINT, CallKind::Unary);
    server.reply(CHECKPOINT, Ok(patch("initial_source")));
    let pending = stored(Some(server.defer_reply(CHECKPOINT)));

    let store = ClientStore::default();
    let platform = server.platform();
    let client = ClientRuntime::new(
        platform.clone(),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    if !props.git_unavailable {
        let mut selection = DiffStore::default();
        selection.select_turn(
            ThreadKey {
                environment: EnvironmentId("env".into()),
                thread: ThreadId("thread".into()),
            },
            RunId("run".into()),
            None,
        );
        let payload: Value = serde_json::from_str(&selection.encode().expect("encode selection"))
            .expect("saved Diff state");
        let record = Record::new("diff-panel-state", None, STORAGE_KEY, 2, payload);
        futures::executor::block_on(platform.write(
            StorageArea::Ordinary,
            vec![StorageWrite {
                key: StorageKey::new("diff-panel-state", None, STORAGE_KEY),
                value: Some(serde_json::to_vec(&record).expect("serialize selection")),
            }],
        ))
        .expect("seed the saved selection before mounting");
    }
    let setup = client.clone();
    let pair = client.pair(server.pairing());
    spawner(
        async move {
            setup
                .settings()
                .update_client(
                    json!({"diffIgnoreWhitespace": false, "wordWrap": false, "diffFilesCollapsed": false, "toolCallVisibility":"showAll"})
                        .as_object()
                        .expect("settings object")
                        .clone(),
                )
                .await
                .expect("initial settings");
            pair.await.expect("paired");
        }
        .boxed_local(),
    );
    let settings = client.settings();
    let history = Rc::new(History::new(props.paths, props.index, props.keyed));
    let previews = server.clone();
    let git_refs = server.clone();
    let ready_file = server.clone();
    let lazy_test = server.clone();
    let finish_file = stored(None);
    let draft_file = server.clone();
    let lazy_draft_file = server.clone();
    let finish_draft_file = stored(None);
    let deep_link = history.clone();
    let host_forward = history.clone();
    let host_replace = history.clone();
    let missing_link = history.clone();
    let host = crate::screens::panel::workspace_panel_host();
    let jump = server.clone();
    let check_jump = server.clone();
    let check_neighbor = server.clone();
    let entries = history.entries;
    let location = Location::parse(&history.snapshot().path);
    let route = location.route.clone();
    let url = stored(None::<UrlState>);
    let services = client.clone();
    let routing = client.clone();
    let pending_comments = client.clone();
    let reads = Rc::new(std::cell::Cell::new(0));
    let failed = stored(None);
    let rejected = stored(None);
    if fail_tool {
        let (send, receive) = futures::channel::oneshot::channel();
        failed.replace(Some(send));
        rejected.replace(Some(receive));
    }
    let backend: Rc<dyn crate::runtime::backend::Backend> = if tool_mode {
        Rc::new(ToolFixtureBackend {
            client,
            reads: reads.clone(),
            rejected,
        })
    } else {
        Rc::new(client)
    };
    let runtime = Rt::new(store.clone(), backend, Choice::Client);
    // The Git preview is read under the thread's workspace mutation, which its projection
    // carries: a panel opened before the projection arrives reads it again once it does.
    let projection = runtime.store.thread(comment_thread());
    let tool_server = server.clone();
    let before_tool_server = server.clone();
    let before_tool_reads = reads.clone();
    view().w_full().h_full()
        .child(view().flex_row()
            .child(tool_mode.then(|| control("t04-check-expansion", move || {
                assert_eq!(before_tool_reads.get(), 0);
                assert!(before_tool_server.calls(TOOL_DETAILS).is_empty());
            })))
            .child(fail_tool.then(|| control("t04-reject-tool", move || {
                failed.replace(None).expect("deferred failure").send(()).expect("live tool read");
            })))
            .child(tool_mode.then(|| control("t04-answer-tool", move || {
                assert_eq!(reads.get(), 1, "the panel dispatched exactly one detail read");
                let calls = tool_server.calls(TOOL_DETAILS);
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0]["threadId"], "thread");
                assert_eq!(calls[0]["itemId"], "tool-edit");
                assert!(!calls[0]["revision"].as_str().unwrap_or_default().is_empty());
                let mut item = file_edit("tool-edit", "src/tool-edit.rs");
                item["changes"] = json!([
                    {"operation":"update","path":"src/tool-edit.rs"},
                    {"operation":"update","path":"src/not-recorded.rs"}
                ]);
                item["diffStr"] = json!(
                    "diff --git a/src/tool-edit.rs b/src/tool-edit.rs\n@@ -1,2 +1,2 @@\n-tool_before\n-tool_gap = 1\n+tool_after\n+tool_gap=1\n\n… output truncated for transport"
                );
                tool_reply.replace(None).expect("deferred tool read")
                    .send(Ok(json!({"item":item}))).expect("live tool read");
            })))
            .child(control("p03-remove-repo", move || removed.as_ref().expect("status stream").unbounded_send(status(false)).expect("live checkout")))
            .child(control("p03-restore-repo", move || updates.as_ref().expect("status stream").unbounded_send(status(true)).expect("live checkout")))
            .child(control("p03-answer", move || {
                if let Some(answer) = pending.replace(None) {
                    answer.send(Ok(patch("updated_source"))).expect("live patch request");
                }
            }))
            .child(control("p03-answer-preview", move || {
                git_preview.replace(None).expect("deferred Git preview")
                    .send(Ok(json!({"cwd":"/workspace/worktree","generatedAt":AT,"sources":[]})))
                    .expect("live Git preview request");
            }))
            .child(control("p03-check-rpcs", move || {
                let calls = server.calls(CHECKPOINT);
                assert_eq!(calls.len(), 2, "mounted patch refetches once");
                assert_eq!(calls[0]["ignoreWhitespace"], false);
                assert_eq!(calls[1]["ignoreWhitespace"], true);
                assert!(server.calls(STATUS).iter().any(|call| call["cwd"] == "/workspace/worktree"));
            }))
            .child(control("p03-fresh-link", move || {
                drop(deep_link.navigate(UrlRequest::Push(DIFF.into())));
            }))
            .child(control("p03-host-forward", move || {
                drop(host_forward.navigate(UrlRequest::Go(1)));
            }))
            .child(control("p03-host-replace", move || {
                drop(host_replace.navigate(UrlRequest::Replace(DIFF.into())));
            }))
            .child(control("p03-noop-go", move || {
                url.get().expect("mounted history").request(UrlRequest::Go(1));
            }))
            .child(control("p03-fresh-missing", move || {
                drop(missing_link.navigate(UrlRequest::Push(MISSING.into())));
            }))
            .child(control("p03-check-missing", move || {
                let url = url.get().expect("mounted history");
                let missing = ThreadKey { environment: EnvironmentId("env".into()), thread: ThreadId("gone".into()) };
                assert_eq!(url.fresh_diff.get_untracked(), Some(missing.clone()), "the fresh marker waits for its thread");
                assert!(!super::active_for_route(&missing, host), "a missing thread has no open Diff");
            }))
            .child(control("p03-script-jump", move || script_jump(&jump)))
            .child(control("p03-check-before-jump", move || {
                let calls = check_jump.calls(PREVIEW);
                assert_eq!(calls.iter().filter(|call| call.get("file").is_some()).count(), 4);
            }))
            .child(control("p03-check-neighbor", move || {
                let files: Vec<_> = check_neighbor.calls(PREVIEW).into_iter().filter_map(|call| call.get("file").map(|file| file["path"].as_str().expect("file path").to_owned())).collect();
                assert!(files.iter().any(|path| path == "src/159.rs"), "the selected file was requested: {files:?}");
                assert!(files.iter().any(|path| path == "src/160.rs"), "the neighboring file was requested: {files:?}");
            }))
            .child(control("p03-script-refs", move || {
                git_refs.reply(REFS, Ok(refs(&[("worktree", None), ("release", None)])));
                git_refs.reply(REFS, Ok(refs(&[("origin/release", Some("origin")), ("team/only", Some("team"))])));
            }))
            .child(control("p03-script-file-patches", move || {
                let small = ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"];
                let files = small.into_iter().chain(["src/lazy.rs"]).map(|path| {
                    json!({"path":path,"previousPath":null,"additions":1,"deletions":1})
                }).collect::<Vec<_>>();
                lazy_test.reply(PREVIEW, Ok(git_preview_answer("", true, json!(files))));
                let patches: String = small.into_iter().map(|path| {
                    format!("diff --git a/{path} b/{path}\n@@ -1 +1 @@\n-before_small\n+after_{path}\n")
                }).collect();
                for _ in small {
                    lazy_test.reply(PREVIEW, Ok(git_preview_answer(&patches, false, Value::Null)));
                }
                finish_file.replace(Some(lazy_test.defer_reply(PREVIEW)));
                lazy_test.reply(PREVIEW, Ok(git_preview_answer(
                    "diff --git a/src/lazy.rs b/src/lazy.rs\n@@ -1 +1 @@\n-before_lazy\n+after_lazy_retry\n",
                    false, Value::Null,
                )));
            }))
            .child(control("p03-script-initial-draft-file", move || {
                draft_file.reply(PREVIEW, Ok(git_preview_answer(DRAFT_PATCH, false, Value::Null)));
            }))
            .child(control("p03-script-lazy-draft-file", {
                move || {
                    lazy_draft_file.reply(PREVIEW, Ok(git_preview_answer("", true, json!([
                        {"path":"src/draft.rs","previousPath":null,"additions":1,"deletions":1}
                    ]))));
                    finish_draft_file.replace(Some(lazy_draft_file.defer_reply(PREVIEW)));
                }
            }))
            .child(control("p03-answer-lazy-draft-file", move || {
                finish_draft_file.replace(None).expect("deferred draft file")
                    .send(Ok(git_preview_answer(DRAFT_PATCH, false, Value::Null)))
                    .expect("live file read");
            }))
            .child(control("p03-fail-file", move || {
                let calls = ready_file.calls(PREVIEW);
                assert_eq!(calls.last().expect("file read is in flight")["file"]["path"], "src/lazy.rs");
                finish_file.replace(None).expect("deferred file read")
                    .send(Ok(json!({"cwd":"/workspace/worktree","generatedAt":AT,"sources":[]})))
                    .expect("live file read");
            }))
            .child(control("p03-open-choice-question", move || {
                let key = comment_thread();
                let generation = store.snapshot().environments[&key.environment].session;
                store.update_thread(&key, generation, |thread| {
                    let projection = Rc::make_mut(thread.projection.as_mut().expect("mounted projection"));
                    projection.runtime_requests.push(serde_json::from_value(json!({
                        "id":"review-question","nodeId":"node","providerTurnId":null,
                        "nativeRequestRef":null,"kind":"user_input","status":"pending",
                        "responseCapability":{"type":"live","providerSessionId":"session"},"createdAt":AT,"resolvedAt":null
                    })).expect("a pending request"));
                    projection.turn_items.push(serde_json::from_value(json!({
                        "type":"user_input_request","id":"review-question-item","threadId":"thread",
                        "runId":null,"nodeId":"node","providerThreadId":null,"providerTurnId":null,
                        "nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"running",
                        "title":null,"startedAt":null,"completedAt":null,"updatedAt":AT,
                        "requestId":"review-question","questions":[{"id":"choice","header":"Scope",
                            "question":"Which scope?","allowCustomAnswer":false,
                            "options":[{"label":"All","description":"Everything"}]}]
                    })).expect("a choice-only question"));
                    true
                });
                let input = pending_comments.pending_user_input(&key).view().expect("active choice question");
                assert_eq!(input.questions[0].allow_custom_answer, Some(Some(false)));
            }))
            .child(control("p03-check-review-routing", move || {
                let key = comment_thread();
                let question = routing.pending_user_input(&key).view().expect("active choice question");
                let drafts = routing.composer_drafts();
                let draft = drafts.view_key(&drafts.thread_draft_key(&key));
                assert_eq!(draft.prompt.matches("t3-context://v1/review-comment/").count(), 2);
                let answer = drafts.view_key(&question.question_draft_key);
                assert!(!answer.prompt.contains("t3-context://v1/review-comment/"));
            }))
            .child(control("p03-back", move || { assert!(url.get().expect("mounted history").go(Direction::Back)); }))
            .child(control("p03-forward", move || { assert!(url.get().expect("mounted history").go(Direction::Forward)); }))
            .child(control("p03-settings", move || {
                let patch = json!({"diffLayout":"split","wordWrap":true,"diffFilesCollapsed":true,"diffIgnoreWhitespace":true});
                let write = settings.update_client(patch.as_object().expect("settings object").clone());
                owner.spawn(async move { write.await.expect("updated Diffs and Appearance settings"); }.boxed_local());
            }))
            .child(text(move || entries.with(|(paths, index)| format!("{index} {}", paths.join(" "))))))
        .child(control("p03-check-one-preview", move || {
            let calls = previews.calls(PREVIEW);
            assert_eq!(calls.len(), 1, "one Git preview read once the projection is loaded: {calls:?}");
        }))
        .child(text(move || format!("Projection {}", if projection.with(Option::is_some) { "loaded" } else { "pending" })))
        .child(t3_app(runtime, route, services, url, location, history))
}

fn t3_app(
    runtime: Rt,
    route: crate::state::nav::Route,
    services: ClientRuntime<environment::EnvironmentPlatform>,
    url: Stored<Option<UrlState>>,
    location: Location,
    history: Rc<History>,
) -> impl IntoElement {
    crate::app::app_tree(runtime, route, move || {
        let urls = UrlState::install(location, navigator(), history);
        url.replace(Some(urls));
        crate::app::provide_client_services(&services);
    })
}

fn control(id: &'static str, press: impl Fn() + 'static) -> impl IntoElement {
    nsh_base::button()
        .accessibility_label(SharedString::from(id))
        .test_id(id)
        .on_press(press)
        .child(text(t("Diff")))
}

fn start(path: &str, git_unavailable: bool) -> Headless {
    start_with_history(&[path], git_unavailable)
}

fn start_with_history(paths: &[&str], git_unavailable: bool) -> Headless {
    start_with_features(paths, git_unavailable, false)
}

fn start_with_features(paths: &[&str], git_unavailable: bool, git_features: bool) -> Headless {
    start_fixture(
        paths,
        paths.len() - 1,
        false,
        git_unavailable,
        git_features,
        900.0,
    )
}

fn start_fixture(
    paths: &[&str],
    index: usize,
    keyed: bool,
    git_unavailable: bool,
    git_features: bool,
    height: f32,
) -> Headless {
    let paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1550.0), px(height)),
        clock: nsh_engine::Clock::manual(std::time::SystemTime::UNIX_EPOCH),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            paths: paths.clone(),
            index,
            keyed,
            git_unavailable,
            git_features,
        }))
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    Headless::start(config).expect("production Diff fixture")
}

fn assert_history(app: &mut Headless, index: usize, paths: &[&str]) {
    app.wait_for(&format!("text:{index} {}", paths.join(" ")))
        .expect("the host has the expected history entries and index");
}

#[test]
fn p03_live_checkout_stops_and_resumes_a_mounted_checkpoint_diff() {
    let mut app = open_diff();
    app.wait_for("text:initial_source")
        .expect("live repository patch");
    app.press("id:p03-remove-repo")
        .expect("checkout becomes a regular folder");
    app.wait_for(NO_REPO).expect("live non-repository state");
    assert!(!app.screen().shows("initial_source"));
    app.press("id:p03-restore-repo")
        .expect("checkout becomes a repository again");
    app.wait_for("Loading checkpoint diff...")
        .expect("recovery asks for a fresh diff");
    app.press("id:p03-answer").expect("complete refreshed diff");
    app.wait_for("text:updated_source")
        .expect("same panel shows the fresh patch");
}

#[test]
fn p03_preferences_update_the_live_thread_diff() {
    let mut app = open_diff();
    app.wait_for("text:initial_source")
        .expect("expanded initial patch");
    let scope = app.screen().id(SCOPE).expect("mounted panel");
    let code_view = app
        .screen()
        .id("id:diff-code-view")
        .expect("mounted diff view");
    app.press("id:p03-settings")
        .expect("change shared settings while Diff is mounted");
    app.wait_for("role:button[Show whitespace changes]")
        .expect("whitespace preference updated");
    app.wait_for("role:button[Disable diff line wrapping]")
        .expect("wrapping preference updated");
    assert_eq!(
        app.screen()
            .accessibility_state("role:button[Split diff view]")
            .expect("layout control")
            .pressed,
        Some(nsh_core::Checked::True)
    );
    app.wait_for("role:button[Expand src/source.rs]")
        .expect("default collapsed preference updated while fetching");
    app.press("role:button[Expand src/source.rs]")
        .expect("expand the rendered file while the replacement is pending");
    app.wait_for("text:initial_source")
        .expect("previous patch remains mounted during the whitespace refetch");
    app.press("id:p03-check-rpcs")
        .expect("check the whitespace flags sent on the wire");
    app.press("id:p03-answer")
        .expect("complete whitespace refetch");
    app.wait_for("text:updated_source")
        .expect("changed whitespace patch appears");
    assert_eq!(app.screen().id(SCOPE), Ok(scope));
    assert_eq!(app.screen().id("id:diff-code-view"), Ok(code_view));
    app.wait_for(HEADER)
        .expect("the user's fold choice survived");
    app.wait_for("role:button[Expand src/source.test.ts]")
        .expect("test file starts visible");
    app.press("role:button[Hide test files]")
        .expect("filter the mounted diff");
    app.wait_for_gone("role:button[Expand src/source.test.ts]", WAIT)
        .expect("test file hidden");
    app.press("role:button[Show file tree]")
        .expect("open the file tree live");
    app.wait_for("role:button[Hide file tree]")
        .expect("file tree toggle reports the new state");
}

fn open_diff() -> Headless {
    let mut app = start(BASE, false);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press_key("mod+d").expect("open Diff from the thread");
    app.wait_for(SCOPE).expect("selected checkpoint scope");
    app
}

#[test]
fn p03_switching_threads_carries_the_open_diff_into_the_return_address() {
    let mut app = open_diff();
    app.wait_for("text:initial_source").expect("initial patch");
    app.press("text:Other thread").expect("switch away");
    app.wait_for_gone(SCOPE, WAIT)
        .expect("the other thread has its own panel");
    app.press("text:Diff history thread")
        .expect("return to the thread");
    app.wait_for(SCOPE)
        .expect("the thread round-trip preserves the open Diff");
    assert_history(&mut app, 2, &[DIFF, OTHER, "/env/thread?diff=true"]);
}

#[test]
fn p03_a_fresh_marked_link_activates_diff_over_existing_panel_state() {
    let mut app = start(BASE, false);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press("role:button[Toggle right panel]")
        .expect("open the launcher");
    app.press("role:button[Files]").expect("open Files");
    app.wait_for("role:tab[Files]")
        .expect("the thread has a Files tab");
    app.press("text:Other thread").expect("switch away");
    assert_history(&mut app, 1, &[BASE, OTHER]);
    app.press("id:p03-fresh-link")
        .expect("deliver a new marked link from the host");
    app.wait_for(SCOPE).expect("fresh marked link selects Diff");
    assert_history(&mut app, 2, &[BASE, OTHER, DIFF]);
    assert_eq!(app.screen().matches("role:tab[Files]"), Ok(true));
}

fn show_files(app: &mut Headless) {
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press("role:button[Toggle right panel]")
        .expect("open the launcher");
    app.press("role:button[Files]").expect("open Files");
    app.wait_for("role:tab[Files]")
        .expect("the thread has panel state");
}

#[test]
fn p03_a_keyless_fresh_link_after_back_replaces_the_forward_entry() {
    let mut app = start_with_history(&[OTHER, BASE], false);
    show_files(&mut app);
    app.press("id:p03-back")
        .expect("go back before delivering the link");
    assert_history(&mut app, 0, &[OTHER, BASE]);
    app.press("id:p03-fresh-link").expect("push from the host");
    assert_history(&mut app, 1, &[OTHER, DIFF]);
    app.wait_for(SCOPE)
        .expect("same index with a new link opens Diff");
}

#[test]
fn p03_a_fresh_link_can_replace_an_unvisited_forward_entry() {
    let mut app = start_fixture(&[BASE, OTHER], 0, true, false, false, 900.0);
    show_files(&mut app);
    app.press("id:p03-fresh-link")
        .expect("push over the unseen forward slot");
    assert_history(&mut app, 1, &[BASE, DIFF]);
    app.wait_for(SCOPE).expect("fresh keyed link opens Diff");
}

#[test]
fn p03_forward_to_an_unvisited_marked_entry_preserves_live_panel_state() {
    for keyed in [false, true] {
        let mut app = start_fixture(&[BASE, DIFF], 0, keyed, false, false, 900.0);
        show_files(&mut app);
        app.press("id:p03-forward")
            .expect("traverse to the old marked entry");
        assert_history(&mut app, 1, &[BASE, DIFF]);
        assert_files_stays_selected(&mut app);
    }
}

fn assert_files_stays_selected(app: &mut Headless) {
    assert!(app.settle());
    assert_eq!(app.screen().matches(SCOPE), Ok(false));
    assert!(
        app.screen()
            .accessibility_state("role:tab[Files]")
            .expect("Files tab")
            .selected
    );
}

#[test]
fn p03_r2_probe_host_browser_forward_keyed_unvisited_must_not_reopen_diff() {
    let mut app = start_fixture(&[BASE, DIFF], 0, true, false, false, 900.0);
    show_files(&mut app);
    app.press("id:p03-host-forward").expect("host Forward");
    assert_history(&mut app, 1, &[BASE, DIFF]);
    assert_files_stays_selected(&mut app);
}

#[test]
fn p03_r2_probe_host_browser_forward_keyless_must_not_reopen_diff() {
    let mut app = start_fixture(&[BASE, DIFF], 0, false, false, false, 900.0);
    show_files(&mut app);
    app.press("id:p03-forward").expect("visit the marked entry");
    assert_history(&mut app, 1, &[BASE, DIFF]);
    assert_files_stays_selected(&mut app);
    app.press("id:p03-back").expect("return to the plain entry");
    assert_history(&mut app, 0, &[BASE, DIFF]);
    app.press("id:p03-host-forward").expect("host Forward");
    assert_history(&mut app, 1, &[BASE, DIFF]);
    assert_files_stays_selected(&mut app);
}

#[test]
fn p03_r2_probe_noop_go_does_not_swallow_fresh_push() {
    let mut app = start_fixture(&[BASE], 0, true, false, false, 900.0);
    show_files(&mut app);
    app.press("id:p03-noop-go")
        .expect("request Go past the tip");
    assert_history(&mut app, 0, &[BASE]);
    assert!(app.settle());
    app.press("id:p03-fresh-link")
        .expect("host pushes the marked link");
    assert_history(&mut app, 1, &[BASE, DIFF]);
    app.wait_for(SCOPE).expect("fresh marked link opens Diff");
}

#[component]
fn MarkerHistory() -> impl IntoElement {
    use crate::state::nav::Navigator;
    use UrlChangeKind::{Current, Push, Replace};
    let history = Rc::new(History::new(vec![MISSING.into()], 0, false));
    let location = Location::parse(MISSING);
    let urls = UrlState::install(
        location.clone(),
        Navigator::new(location.route),
        history.clone(),
    );
    let steps = stored(
        [
            (Push, 1, MISSING, false),
            (Current, 1, MISSING, true),
            (Replace, 1, MISSING, false),
            (Push, 2, MISSING, true),
            (Current, 3, MISSING, false),
            (Push, 4, MISSING, true),
            (Current, 4, "/env/gone", false),
        ]
        .into_iter(),
    );
    view()
        .child(control("advance-history", move || {
            let (kind, history_index, path, can_go_forward) =
                steps.with(|steps| steps.next().expect("next notification"));
            let snapshot = UrlSnapshot {
                path: path.into(),
                history_index,
                can_go_forward,
                ..history.snapshot()
            };
            history
                .updates
                .unbounded_send(UrlChange { snapshot, kind })
                .expect("live history");
        }))
        .child(text(move || {
            format!(
                "{} forward={} marker={}",
                urls.entry_identity().unwrap_or_default(),
                urls.can_go_forward.get(),
                urls.fresh_diff.with(|key| key
                    .as_ref()
                    .map_or("none", |key| key.thread.0.as_str())
                    .to_owned())
            )
        }))
}

#[test]
fn p03_current_snapshots_preserve_only_the_same_pending_marker() {
    static FIXTURE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        ..EngineConfig::new(Root::of::<MarkerHistory>())
    })
    .expect("history fixture");
    app.wait_for("text:index:0 forward=false marker=none")
        .expect("initial Current cannot open Diff");
    for expected in [
        "index:1 forward=false marker=gone",
        "index:1 forward=true marker=gone",
        "index:1 forward=false marker=none",
        "index:2 forward=true marker=gone",
        "index:3 forward=false marker=none",
        "index:4 forward=true marker=gone",
        "index:4 forward=false marker=none",
    ] {
        app.press("id:advance-history")
            .expect("publish notification");
        app.wait_for(&format!("text:{expected}"))
            .expect("applied history notification");
    }
}

#[test]
fn p03_a_marked_replace_preserves_live_panel_state() {
    let mut app = start(BASE, false);
    show_files(&mut app);
    app.press("id:p03-host-replace")
        .expect("replace the address");
    assert_history(&mut app, 0, &[DIFF]);
    assert_files_stays_selected(&mut app);
}

#[test]
fn p03_a_fresh_marked_link_to_a_missing_thread_waits_for_the_shell() {
    let mut app = start(BASE, false);
    app.wait_for("text:Diff history thread")
        .expect("the valid shell is live");
    app.press("id:p03-fresh-missing")
        .expect("push the missing thread");
    assert_history(&mut app, 1, &[BASE, MISSING]);
    app.press("id:p03-check-missing")
        .expect("the host refused to open a missing thread");
    assert_eq!(app.screen().matches("role:tab[Diff]"), Ok(false));
}

#[test]
fn p03_the_launcher_disables_diff_until_the_checkout_recovers() {
    const DIFF_LAUNCHER: &str = "role:button[Diff]";
    let mut app = start(BASE, false);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press("role:button[Toggle right panel]")
        .expect("open the launcher");
    app.wait_for(DIFF_LAUNCHER)
        .expect("the Diff launcher is registered");
    app.press("id:p03-remove-repo")
        .expect("the checkout becomes a regular directory");
    app.wait_for("text:Available for Git repositories.")
        .expect("explain the disabled launcher");
    assert!(
        app.screen()
            .accessibility_state(DIFF_LAUNCHER)
            .expect("Diff launcher")
            .disabled
    );
    app.press_key("d").expect("try the launcher accelerator");
    assert_eq!(app.screen().matches("role:tab[Diff]"), Ok(false));
    app.press("id:p03-restore-repo")
        .expect("restore the repository");
    app.wait_for_gone("text:Available for Git repositories.", WAIT)
        .expect("launcher availability updates");
    app.press(DIFF_LAUNCHER)
        .expect("open Diff through the recovered launcher");
    app.wait_for(SCOPE).expect("the repository's Diff is open");
}

fn refs(rows: &[(&str, Option<&str>)]) -> Value {
    let refs = rows.iter().map(|(name, remote)| {
        json!({"name":name,"isRemote":remote.is_some(),"remoteName":remote,"current":*name == "worktree",
            "isDefault":false,"worktreePath":null})
    }).collect::<Vec<_>>();
    json!({"totalCount":refs.len(),"refs":refs,"isRepo":true,"hasPrimaryRemote":true,"nextCursor":null})
}

fn git_preview_answer(diff: &str, truncated: bool, files: Value) -> Value {
    let mut source = json!({"id":"branch-range","kind":"branch-range","title":"Git diff",
        "baseRef":null,"headRef":"worktree","diff":diff,"diffHash":"hash","truncated":truncated});
    if !files.is_null() {
        source["files"] = files;
    }
    json!({"cwd":"/workspace/worktree","generatedAt":AT,"sources":[source]})
}

fn open_git_fixture() -> Headless {
    let mut app = start_with_features(&[DIFF], false, true);
    app.wait_for(SCOPE).expect("the checkpoint diff is open");
    app
}

fn select_changes(app: &mut Headless) {
    app.press(SCOPE).expect("open the diff scope menu");
    app.press("role:menuitemradio[Changes]")
        .expect("select Changes");
    app.wait_for("role:button[Diff scope: Changes]")
        .expect("the Git diff is selected");
}

#[test]
fn p03_the_comparison_picker_selects_a_remote_ref_and_resets_to_automatic() {
    let mut app = open_git_fixture();
    select_changes(&mut app);
    app.wait_for("label:Comparing worktree against Automatic")
        .expect("the comparison has an accessible label");
    app.hover("label:Comparing worktree against Automatic")
        .expect("hover the comparison");
    app.wait_for("text:worktree → Automatic")
        .expect("the comparison shows both refs on hover");
    app.press("id:p03-script-refs")
        .expect("script the local and remote ref results");
    app.press("id:diff-base-ref")
        .expect("open the comparison chooser");
    app.wait_for("role:switch[Use remote version of release]")
        .expect("local and origin refs form one row");
    assert_eq!(app.screen().matches("role:button[worktree]"), Ok(false));
    app.press("role:button[release]")
        .expect("choose the local branch");
    app.wait_for("role:button[Change comparison target. Currently release]")
        .expect("local comparison is selected");
    app.press("id:p03-script-refs")
        .expect("script ref results for reopening");
    app.press("id:diff-base-ref")
        .expect("reopen the comparison chooser");
    app.wait_for("role:switch[Use remote version of release]")
        .expect("the remote version is available");
    app.press("role:switch[Use remote version of release]")
        .expect("compare with the remote branch");
    app.wait_for("role:button[Change comparison target. Currently origin/release]")
        .expect("remote comparison is selected");
    app.press("role:button[Automatic]")
        .expect("restore automatic comparison");
    app.wait_for("role:button[Change comparison target. Currently Automatic]")
        .expect("automatic comparison is selected");
}

fn script_jump(server: &environment::FakeEnvironment) {
    let paths: Vec<_> = (1..=160)
        .map(|index| format!("src/{index:03}.rs"))
        .collect();
    let files: Vec<_> = paths
        .iter()
        .map(|path| json!({"path":path,"previousPath":null,"additions":1,"deletions":1}))
        .collect();
    server.reply(PREVIEW, Ok(git_preview_answer("", true, json!(files))));
    let first: String = paths[..4].iter().map(|path| {
        let context = " context line\n".repeat(179);
        format!("diff --git a/{path} b/{path}\n@@ -1,180 +1,180 @@\n-before\n+initial-{path}\n{context}")
    }).collect();
    for _ in 0..4 {
        server.reply(PREVIEW, Ok(git_preview_answer(&first, false, Value::Null)));
    }
    let tail: String = paths[4..]
        .iter()
        .map(|path| {
            let mut patch = format!("diff --git a/{path} b/{path}\n");
            if matches!(path.as_str(), "src/159.rs" | "src/160.rs") {
                patch.push_str(&format!("@@ -1 +1 @@\n-before\n+jump-{path}\n"));
            }
            patch
        })
        .collect();
    for _ in 4..paths.len() {
        server.reply(PREVIEW, Ok(git_preview_answer(&tail, false, Value::Null)));
    }
}

#[test]
fn p03_a_file_tree_jump_loads_the_visible_deferred_neighbor() {
    let mut app = start_fixture(&[DIFF], 0, false, false, true, 1500.0);
    app.wait_for(SCOPE).expect("checkpoint scope open");
    app.press("id:p03-script-jump")
        .expect("script a long truncated patch");
    select_changes(&mut app);
    app.wait_for("text:initial-src/001.rs")
        .expect("first patch appears");
    app.wait_for("role:button[Refresh diff]")
        .expect("the first batch has settled");
    app.press("id:p03-check-before-jump")
        .expect("only the first four files were requested");
    app.press("role:button[Show file tree]")
        .expect("show changed files");
    app.wheel("label:Changes files", point(px(0.0), px(6000.0)))
        .expect("scroll the file tree to its end");
    app.press("text:159.rs")
        .expect("reveal the penultimate file");
    app.run_for(std::time::Duration::from_secs(1))
        .expect("finish the animated reveal");
    app.press("id:p03-check-neighbor")
        .expect("both patches were requested");
    app.wait_for("role:button[Collapse src/160.rs]")
        .expect("the neighboring header is in view");
    app.wait_for("text:jump-src/160.rs")
        .expect("the visible neighbor loads too");
}

#[test]
fn p03_a_deferred_file_shows_a_loading_boundary_and_can_be_retried_in_place() {
    let mut app = open_git_fixture();
    app.press("id:p03-script-file-patches")
        .expect("script a truncated repository preview");
    select_changes(&mut app);
    app.wait_for("text:after_src/a.rs")
        .expect("the first batch settled");
    app.wait_for("label:Loading diff…")
        .expect("the file boundary is pending");
    app.wait_for("role:button[Collapse src/lazy.rs]")
        .expect("the pending header keeps its file name");
    app.wait_for("role:button[Refreshing diff]")
        .expect("file reads count as refreshing");
    app.press("id:p03-fail-file").expect("fail the file read");
    app.wait_for("role:button[Retry loading diff]")
        .expect("the failed file offers retry");
    app.press("role:button[Retry loading diff]")
        .expect("retry just the failed file");
    app.wait_for("text:after_lazy_retry")
        .expect("the retry filled the file's patch");
    app.wait_for_gone("role:button[Retry loading diff]", WAIT)
        .expect("the file recovered");
}

#[test]
fn p03_diff_actions_replace_the_current_entry() {
    let mut app = start_with_history(&[OTHER, BASE], false);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press_key("mod+d").expect("open Diff");
    app.wait_for(SCOPE).expect("Diff is open");
    assert_history(&mut app, 1, &[OTHER, DIFF]);
    app.press("role:button[Add panel surface]")
        .expect("add a tab");
    app.press("role:menuitem[Files]").expect("open Files");
    app.wait_for_gone(SCOPE, WAIT).expect("Files is selected");
    assert_history(&mut app, 1, &[OTHER, BASE]);
    app.press("role:tab[Diff]").expect("select Diff");
    app.wait_for(SCOPE).expect("Diff is selected again");
    assert_history(&mut app, 1, &[OTHER, DIFF]);
    app.press_key("mod+d").expect("close Diff");
    app.wait_for_gone(SCOPE, WAIT).expect("Diff is closed");
    assert_history(&mut app, 1, &[OTHER, BASE]);
    app.press("id:p03-back").expect("Back leaves the thread");
    assert_history(&mut app, 0, &[OTHER, BASE]);
    app.press("id:p03-forward")
        .expect("Forward returns to the thread");
    assert_history(&mut app, 1, &[OTHER, BASE]);
    app.wait_for_gone(SCOPE, WAIT)
        .expect("Forward preserves the closed Diff");
}

#[test]
fn p03_traversing_marked_and_plain_entries_preserves_the_files_tab() {
    let paths = [DIFF, OTHER, THREAD];
    let mut app = start_with_history(&paths, false);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    app.press("role:button[Toggle right panel]")
        .expect("open the panel launcher");
    app.wait_for("role:button[Files]").expect("Files launcher");
    app.press("role:button[Files]").expect("open Files");
    app.wait_for("role:tab[Files]").expect("Files is showing");
    assert_history(&mut app, 2, &paths);

    for (step, index) in [("id:p03-back", 0), ("id:p03-forward", 2)] {
        app.press(step).expect("navigate to the other thread");
        app.wait_for_gone("role:tab[Files]", WAIT)
            .expect("other thread does not show Files");
        app.press(step).expect("navigate to the thread with Files");
        assert_history(&mut app, index, &paths);
        app.wait_for("role:tab[Files]")
            .expect("the panel remains open");
        assert!(
            app.screen()
                .accessibility_state("role:tab[Files]")
                .expect("Files tab")
                .selected
        );
    }
}

#[test]
fn p03_a_marked_link_to_a_missing_thread_does_not_open_diff() {
    assert_no_diff_for_missing_target("/env/gone?diff=true");
}

#[test]
fn p03_a_marked_link_to_a_missing_environment_does_not_open_diff() {
    assert_no_diff_for_missing_target("/nowhere/thread?diff=true");
}

fn assert_no_diff_for_missing_target(path: &str) {
    let mut app = start(path, false);
    app.wait_for("text:Diff history thread")
        .expect("the valid environment's shell loaded");
    assert_eq!(app.screen().count("role:tab[Diff]"), Ok(0));
}

#[test]
fn p03_thread_url_cold_open_loads_the_saved_scope() {
    let mut reloaded = start(DIFF, false);
    reloaded
        .wait_for(SCOPE)
        .expect("cold URL opens Diff without a tab action");
    reloaded
        .wait_for("text:initial_source")
        .expect("deep link restores the saved checkpoint");
}

#[test]
fn p03_git_status_error_explains_an_unavailable_git_executable() {
    let mut app = start(BASE, true);
    app.wait_for("text:Diff history thread")
        .expect("thread is available");
    // Only one preview reply is scripted: open the panel once the thread's projection (and so
    // the workspace mutation the preview is read under) is in.
    app.wait_for("text:Projection loaded")
        .expect("the thread's projection loaded");
    app.press_key("mod+d")
        .expect("open Changes from the thread");
    app.wait_for("Loading changes...")
        .expect("a Git status error does not hide a pending preview");
    app.press("id:p03-answer-preview")
        .expect("answer with no patch");
    app.wait_for("text:/Git executable not found/")
        .expect("Git failure explains the empty patch");
    app.wait_for("No patch available for this selection.")
        .expect("failed preview is not an empty diff");
    app.press("id:p03-check-one-preview")
        .expect("the panel read the preview once");
}

fn comment_thread() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("thread".into()),
    }
}

#[test]
fn p03_inline_review_comments_route_to_the_composer_with_a_choice_question_pending() {
    const EDITOR: &str = "id:review-comment-editor";
    static UI: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _fixture = UI.lock().expect("proof fixture");
    let mut app = open_diff();
    app.wait_for("text:initial_source").expect("file code");
    for (index, comment) in ["Note for the thread", "Note while choosing"]
        .into_iter()
        .enumerate()
    {
        if index > 0 {
            app.press("id:p03-open-choice-question")
                .expect("activate the choice question");
        }
        app.press("id:diff-code-view >> text:1 >> nth=1")
            .expect("select the added line");
        app.press("role:button[Add comment]")
            .expect("open inline editor");
        app.type_text(EDITOR, comment).expect("write a comment");
        app.press_key("Ctrl+Enter").expect("submit the comment");
        app.wait_for(comment).expect("rendered saved annotation");
    }
    app.press("id:p03-check-review-routing")
        .expect("check thread and question drafts");
}

#[test]
fn t04_open_diff_from_an_expanded_work_row_loads_the_tool_call_scope() {
    let _guard = TOOL_UI.lock().expect("tool fixture");
    let mut app = start(TOOL_PATH, false);
    app.wait_for("id:work-entry-tool-edit")
        .expect("file edit row");
    app.press("id:work-entry-tool-edit")
        .expect("expand the edit");
    app.wait_for("text:update src/tool-edit.rs")
        .expect("recorded operations");
    assert!(!app.screen().shows("Loading tool call diff..."));
    assert!(!app.screen().matches("id:diff-code-view").unwrap());
    app.press("id:t04-check-expansion")
        .expect("verify expansion made no detail request");
    app.press("role:button[Open diff]")
        .expect("open the tool-call scope");
    app.wait_for("role:button[Diff scope: Tool call]")
        .expect("tool-call scope");
    app.wait_for("Loading tool call diff...")
        .expect("deferred detail read");
    app.press("id:t04-answer-tool")
        .expect("return the recorded diff");
    app.wait_for("text:tool_after")
        .expect("styled diff of the requested call");
    app.wait_for(TOOL_TRUNCATED)
        .expect("truncation is visible in the panel");
    app.wait_for("This tool call changed 2 files. The recorded patch omits 1 of them.")
        .expect("the notice counts changes outside the recorded patch");
    app.wait_for("text:tool_gap = 1")
        .expect("recorded old-side spelling");
    app.press("role:button[Hide whitespace changes]")
        .expect("toggle the selected tool patch");
    app.wait_for_gone("text:tool_gap = 1", WAIT)
        .expect("whitespace-only rows become context");
    app.wait_for("text:tool_gap=1")
        .expect("context keeps the original new-side spelling");
    app.wait_for("text:tool_after")
        .expect("semantic change remains");
    assert!(app.screen().matches("id:diff-code-view").unwrap());
}

const DRAFT_PATCH: &str =
    "diff --git a/src/draft.rs b/src/draft.rs\n@@ -8 +8 @@\n-before_draft\n+after_draft\n";
const EDITOR: &str = "id:review-comment-editor";

#[test]
fn p03_an_open_draft_survives_a_lazy_reload_of_its_file() {
    let mut app = open_git_fixture();
    app.press("id:p03-script-initial-draft-file")
        .expect("initial Git diff");
    select_changes(&mut app);
    app.wait_for("text:after_draft").expect("file patch");
    app.press("text:8 >> nth=1").expect("select the addition");
    app.press("role:button[Add comment]").expect("open draft");
    app.type_text(EDITOR, "Keep this draft")
        .expect("write a comment");

    app.press("id:p03-script-lazy-draft-file")
        .expect("defer the file on refresh");
    app.press("role:button[Refresh diff]")
        .expect("refresh Git patch");
    app.wait_for("label:Loading diff…")
        .expect("lazy read is pending");
    app.wait_for_gone(EDITOR, WAIT).expect("the row is pending");
    app.press("id:p03-answer-lazy-draft-file")
        .expect("restore the selected lines");
    app.wait_for(EDITOR).expect("the same editor returns");
    assert_eq!(
        app.screen().input_text(EDITOR).unwrap(),
        Some("Keep this draft")
    );
}

#[test]
fn t04_tool_call_detail_errors_are_shown_in_the_open_panel() {
    let _guard = TOOL_UI.lock().expect("tool fixture");
    let mut app = start(FAILED_TOOL_PATH, false);
    app.wait_for("id:work-entry-tool-edit")
        .expect("file edit row");
    app.press("id:work-entry-tool-edit")
        .expect("expand the edit");
    app.press("role:button[Open diff]")
        .expect("open the tool-call scope");
    app.wait_for("Loading tool call diff...")
        .expect("pending detail read");
    app.press("id:t04-reject-tool")
        .expect("resolve detail with an error");
    app.wait_for("invalid payload: Recorded tool unavailable")
        .expect("detail error in the panel");
    app.wait_for_gone("Loading tool call diff...", WAIT)
        .expect("loading cleared");
}
