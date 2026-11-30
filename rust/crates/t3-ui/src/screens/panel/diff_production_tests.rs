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
        url::{Location, RoutePolicy, UrlClient, UrlRequest, UrlSnapshot, UrlState},
    },
};

const STATUS: &str = "subscribeVcsStatus";
const CHECKPOINT: &str = "orchestration.getFullThreadDiff";
const BASE: &str = "/env/thread?filter=one%20two#anchor";
const DIFF: &str = "/env/thread?filter=one%20two&diff=true#anchor";
const THREAD: &str = "/env/thread";
const OTHER: &str = "/env/other";
const SCOPE: &str = "role:button[Diff scope: Latest turn]";
const NO_REPO: &str = "Turn diffs are unavailable because this project is not a git repository.";
const HEADER: &str = "role:button[Collapse src/source.rs]";
const AT: &str = "2026-11-30T12:00:00.000Z";

struct History {
    entries: Signal<(Vec<String>, usize)>,
    updates: mpsc::UnboundedSender<UrlSnapshot>,
    receiver: RefCell<Option<mpsc::UnboundedReceiver<UrlSnapshot>>>,
}

impl History {
    fn new(paths: Vec<String>) -> Self {
        let (updates, receiver) = mpsc::unbounded();
        let index = paths.len() - 1;
        Self {
            entries: signal((paths, index)),
            updates,
            receiver: RefCell::new(Some(receiver)),
        }
    }

    fn snapshot(&self) -> UrlSnapshot {
        self.entries.with_untracked(|(paths, index)| UrlSnapshot {
            path: paths[*index].clone(),
            history_index: *index as u64,
            entry_key: None,
            can_go_back: *index > 0,
            can_go_forward: *index + 1 < paths.len(),
            policy: Some(RoutePolicy::for_client(true)),
        })
    }
}

impl UrlClient for History {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
        futures::stream::iter([self.snapshot()])
            .chain(
                self.receiver
                    .borrow_mut()
                    .take()
                    .expect("one history observer"),
            )
            .boxed_local()
    }

    fn navigate(&self, request: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
        self.entries.update(|(paths, index)| match request {
            UrlRequest::Go(delta) => {
                *index = index
                    .saturating_add_signed(delta as isize)
                    .min(paths.len() - 1)
            }
            UrlRequest::Push(path) => {
                paths.truncate(*index + 1);
                paths.push(path);
                *index += 1;
            }
            UrlRequest::Replace(path) => paths[*index] = path,
            other => panic!("unexpected history request {other:?}"),
        });
        self.updates
            .unbounded_send(self.snapshot())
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

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    paths: Vec<String>,
    git_unavailable: bool,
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
    server.set_thread("thread", projection);
    server.set_thread(
        "other",
        environment::projection("other", "Other thread", json!([]), json!([])),
    );
    server.set_permissions(&["orchestration:read", "filesystem:read"]);
    server.register(STATUS, CallKind::Stream);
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
                    json!({"diffIgnoreWhitespace": false, "wordWrap": false, "diffFilesCollapsed": false})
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
    let history = Rc::new(History::new(props.paths));
    let entries = history.entries;
    let location = Location::parse(&history.snapshot().path);
    let route = location.route.clone();
    let url = stored(None::<UrlState>);
    let services = client.clone();
    let runtime = Rt::new(store, Rc::new(client), Choice::Client);
    view().w_full().h_full()
        .child(view().flex_row()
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
            .child(control("p03-back", move || { assert!(url.get().expect("mounted history").go(Direction::Back)); }))
            .child(control("p03-forward", move || { assert!(url.get().expect("mounted history").go(Direction::Forward)); }))
            .child(control("p03-settings", move || {
                let patch = json!({"diffLayout":"split","wordWrap":true,"diffFilesCollapsed":true,"diffIgnoreWhitespace":true});
                let write = settings.update_client(patch.as_object().expect("settings object").clone());
                owner.spawn(async move { write.await.expect("updated Diffs and Appearance settings"); }.boxed_local());
            }))
            .child(text(move || entries.with(|(paths, index)| format!("{index} {}", paths.join(" "))))))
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
        .test_id(id)
        .on_press(press)
        .child(text(t("Diff")))
}

fn start(path: &str, git_unavailable: bool) -> Headless {
    start_with_history(&[path], git_unavailable)
}

fn start_with_history(paths: &[&str], git_unavailable: bool) -> Headless {
    let paths: Vec<_> = paths.iter().map(|path| (*path).to_owned()).collect();
    Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1550.0), px(900.0)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            paths: paths.clone(),
            git_unavailable,
        }))
    })
    .expect("production Diff fixture")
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
fn p03_switching_threads_preserves_the_open_diff_on_a_plain_url() {
    let mut app = open_diff();
    app.wait_for("text:initial_source").expect("initial patch");
    app.press("text:Other thread").expect("switch away");
    app.wait_for_gone(SCOPE, WAIT)
        .expect("the other thread has its own panel");
    app.press("text:Diff history thread")
        .expect("return to the thread");
    app.wait_for(SCOPE)
        .expect("the plain URL preserves the open Diff");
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
}
