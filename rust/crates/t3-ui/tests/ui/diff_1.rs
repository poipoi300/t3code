//! DIFF-1/2/3: the diff panel as the right panel mounts it, fed by snapshots the client's own
//! derivations build (selection, body, files, tree, comment annotations).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};

use futures::channel::mpsc;
use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use t3_client::types::{EnvironmentId, ThreadId, ThreadKey};
use t3_client::view_logic::shell::diff_state::Selection;
use t3_client::workspace::diff_panel::{
    BranchCommitsView, DiffPanelSnapshot, ShownFiles,
    comments::{CommentAnnotation, ExcerptMap, Side},
    files::{RenderablePatch, renderable_patch},
    logic::{FileAccess, PatchState, TurnSummary, resolve_body, resolve_selection},
    tree::{diff_file_tree, diff_file_tree_entries},
};
use t3_contracts::base_schemas::RunId;
use t3_contracts::settings::{DiffLayout, TimestampFormat};
use t3_ui::screens::panel::diff::{DiffPanelBackend, DiffPanelRuntime, diff_panel};

use crate::support::{DESKTOP, PHONE};

pub const PATCH: &str = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n@@ -10,3 +10,3 @@\n keep\n-old\n+new\n tail\ndiff --git a/src/a.test.ts b/src/a.test.ts\n--- a/src/a.test.ts\n+++ b/src/a.test.ts\n@@ -1 +1 @@\n-x\n+y\n";

pub fn key() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("env".into()),
        thread: ThreadId("t1".into()),
    }
}

#[derive(Clone)]
pub struct Inputs {
    pub thread: bool,
    pub repo: bool,
    pub patch: Option<Cow<'static, str>>,
    pub replacement_patch: Option<Cow<'static, str>>,
    pub turns: Vec<TurnSummary>,
    pub selection: Selection,
    pub pending: bool,
    pub git_preview: bool,
    pub collapsed: BTreeSet<String>,
    pub layout: DiffLayout,
    pub file_tree_open: bool,
    pub hide_test_files: bool,
    pub comments: Vec<CommentAnnotation>,
}

impl Default for Inputs {
    fn default() -> Self {
        Self {
            thread: true,
            repo: true,
            patch: Some(PATCH.into()),
            replacement_patch: None,
            turns: vec![TurnSummary {
                run_id: RunId("r1".into()),
                turn_count: 1,
                completed_at: "2026-11-14T10:00:00.000Z".into(),
            }],
            selection: Selection::Turn {
                turn_id: RunId("r1".into()),
                file_path: None,
                reveal_request_id: 1,
            },
            pending: false,
            git_preview: false,
            collapsed: BTreeSet::new(),
            layout: DiffLayout::Stacked,
            file_tree_open: false,
            hide_test_files: false,
            comments: Vec::new(),
        }
    }
}

/// The client's derivations over the inputs, as `DiffPanelService::watch` composes them.
pub fn snapshot(inputs: &Inputs) -> DiffPanelSnapshot {
    let selection = if inputs.git_preview {
        Selection::default()
    } else {
        inputs.selection.clone()
    };
    let resolved = resolve_selection(&key(), &selection, &inputs.turns, None);
    let patch = inputs.patch.as_deref().map(Rc::<str>::from);
    let state = PatchState {
        pending: inputs.pending,
        answered: patch.is_some(),
        patch: patch.clone(),
        ..Default::default()
    };
    let renderable = patch.as_ref().and_then(renderable_patch);
    let access = FileAccess {
        allowed: true,
        pending: false,
        error: None,
    };
    let view = resolve_body(
        inputs.thread,
        inputs.repo,
        &resolved,
        &inputs.turns,
        &access,
        &state,
        renderable.as_ref(),
    );
    let (shown, shown_files, file_keys, tree) = match &renderable {
        Some(RenderablePatch::Files(files)) => {
            let keys = files.file_keys(false);
            let shown_files: Vec<_> = files
                .files
                .iter()
                .zip(&keys)
                .map(|(f, k)| (k.clone(), f.path().to_owned()))
                .collect();
            let indices: Vec<usize> = (0..files.files.len()).collect();
            let shown = Rc::new(ShownFiles {
                map: ExcerptMap::new(&files.files),
                files: files.clone(),
                indices,
            });
            let tree = diff_file_tree(&diff_file_tree_entries(&files.files));
            (Some(shown), shown_files, keys, tree)
        }
        _ => (None, Vec::new(), Vec::new(), Vec::new()),
    };
    DiffPanelSnapshot {
        thread_present: inputs.thread,
        turns: Rc::new(inputs.turns.clone()),
        view,
        shown_patch: patch.filter(|_| shown.is_some()),
        shown_files: Rc::new(shown_files),
        file_keys: Rc::new(file_keys),
        collapsed: Rc::new(inputs.collapsed.clone()),
        shown,
        annotations: Rc::new(inputs.comments.clone()),
        tree: Rc::new(tree),
        test_file_count: 1,
        layout: inputs.layout.clone(),
        word_wrap: false,
        timestamp_format: TimestampFormat::Locale,
        ignore_whitespace: false,
        hide_test_files: inputs.hide_test_files,
        file_tree_open: inputs.file_tree_open,
        can_refresh: inputs.git_preview,
        refreshing: inputs.git_preview && inputs.pending,
        comparison: None,
        base_refs: None,
        file_patches: None,
        resolved,
    }
}

/// A backend that records what the panel asks and answers with the next snapshot.
/// The engine runs on its own thread: inputs go in and recorded calls come out through these.
static INPUTS: Mutex<Option<Inputs>> = Mutex::new(None);
static CALLS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub fn calls() -> Vec<String> {
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn record(call: String) {
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).push(call);
}

pub struct Fake {
    pub inputs: RefCell<Inputs>,
    pub sinks: RefCell<Vec<mpsc::UnboundedSender<Rc<DiffPanelSnapshot>>>>,
}

impl Fake {
    pub fn new(inputs: Inputs) -> Rc<Self> {
        Rc::new(Self {
            inputs: RefCell::new(inputs),
            sinks: RefCell::new(Vec::new()),
        })
    }
    fn publish(&self) {
        let next = Rc::new(snapshot(&self.inputs.borrow()));
        self.sinks
            .borrow_mut()
            .retain(|sink| sink.unbounded_send(next.clone()).is_ok());
    }
    fn done(&self) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        async { Ok(()) }.boxed_local()
    }
}

impl DiffPanelBackend for Fake {
    fn watch(&self, _: ThreadKey) -> LocalBoxStream<'static, Rc<DiffPanelSnapshot>> {
        let (sink, stream) = mpsc::unbounded();
        let _ = sink.unbounded_send(Rc::new(snapshot(&self.inputs.borrow())));
        self.sinks.borrow_mut().push(sink);
        stream.boxed_local()
    }
    fn watch_repository(&self, _: ThreadKey) -> LocalBoxStream<'static, bool> {
        futures::stream::once(async { true }).boxed_local()
    }
    fn base_refs(
        &self,
        _: t3_client::workspace::diff_panel::BaseRefTarget,
        _: String,
    ) -> LocalBoxFuture<
        'static,
        Result<Vec<t3_client::workspace::diff_panel::BaseRefChoice>, t3_client::ClientError>,
    > {
        async { Ok(Vec::new()) }.boxed_local()
    }
    fn select_base_ref(
        &self,
        _: &t3_client::workspace::diff_panel::BaseRefTarget,
        _: Option<&str>,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        self.done()
    }
    fn branch_commits(&self, _: &ThreadKey) -> LocalBoxStream<'static, BranchCommitsView> {
        futures::stream::empty().boxed_local()
    }
    fn select_scope(
        &self,
        _: &ThreadKey,
        value: &str,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        record(format!("scope:{value}"));
        self.done()
    }
    fn select_tool_call(
        &self,
        _: &ThreadKey,
        _: t3_contracts::orchestration_v2::OrchestrationV2GetTurnItemInput,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        unreachable!("the standalone diff fixture has no timeline")
    }
    fn select_turn(
        &self,
        _: &ThreadKey,
        run: RunId,
        file_path: &str,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        record(format!("turn:{}:{file_path}", run.0));
        self.done()
    }
    fn set_layout(
        &self,
        layout: DiffLayout,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        record(format!("layout:{layout:?}"));
        self.inputs.borrow_mut().layout = layout;
        self.publish();
        self.done()
    }
    fn set_ignore_whitespace(&self, ignore: bool) {
        record(format!("whitespace:{ignore}"));
    }
    fn set_hide_test_files(
        &self,
        hide: bool,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        record(format!("tests:{hide}"));
        // As the client: the choice shows at once, and its save runs when polled.
        self.inputs.borrow_mut().hide_test_files = hide;
        self.publish();
        async move {
            record(format!("saved tests:{hide}"));
            Ok(())
        }
        .boxed_local()
    }
    fn set_file_tree_open(
        &self,
        open: bool,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::ClientError>> {
        record(format!("tree:{open}"));
        self.inputs.borrow_mut().file_tree_open = open;
        self.publish();
        self.done()
    }
    fn toggle_file(&self, _: &DiffPanelSnapshot, file_key: &str) {
        record("toggle".into());
        {
            let mut inputs = self.inputs.borrow_mut();
            if !inputs.collapsed.remove(file_key) {
                inputs.collapsed.insert(file_key.to_owned());
            }
        }
        self.publish();
    }
    fn unfold_file(&self, _: &DiffPanelSnapshot, file_key: &str) {
        record("unfold".into());
        self.inputs.borrow_mut().collapsed.remove(file_key);
        self.publish();
    }
    fn toggle_all_files(&self, snapshot: &DiffPanelSnapshot) {
        record("all".into());
        {
            let mut inputs = self.inputs.borrow_mut();
            let keys: Vec<String> = snapshot
                .shown_files
                .iter()
                .map(|(k, _)| k.clone())
                .collect();
            inputs.collapsed =
                t3_client::workspace::diff_panel::logic::toggle_all_files(&keys, &inputs.collapsed);
        }
        self.publish();
    }
    fn refresh(&self, _: &ThreadKey) {
        record("refresh".into());
    }
    fn draft_comment_label(
        &self,
        _: &DiffPanelSnapshot,
        side: Side,
        lines: (usize, usize),
    ) -> Option<String> {
        record(format!("range:{side:?}:{}-{}", lines.0, lines.1));
        Some("+11".into())
    }
    fn add_review_comment(
        &self,
        _: &ThreadKey,
        _: &DiffPanelSnapshot,
        side: Side,
        lines: (usize, usize),
        text: &str,
    ) -> Result<(), t3_client::ClientError> {
        record(format!("comment:{text}"));
        self.inputs.borrow_mut().comments.push(CommentAnnotation {
            id: "c1".into(),
            side,
            line: lines.1,
            range_label: "+11".into(),
            text: text.into(),
        });
        self.publish();
        Ok(())
    }
    fn remove_review_comment(&self, _: &ThreadKey, id: &str) -> Result<(), t3_client::ClientError> {
        record(format!("remove:{id}"));
        self.inputs.borrow_mut().comments.retain(|c| c.id != id);
        self.publish();
        Ok(())
    }
}

#[component]
fn PanelFixture() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let inputs = INPUTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .expect("inputs installed");
    let replacement = inputs.replacement_patch.clone();
    let fake = Fake::new(inputs);
    let publisher = fake.clone();
    view()
        .w_full()
        .h_full()
        .child(replacement.map(|patch| {
            nsh_base::button()
                .test_id("replace-diff-fixture")
                .child(text("Replace patch fixture"))
                .on_press(move || {
                    publisher.inputs.borrow_mut().patch = Some(patch.clone());
                    publisher.publish();
                })
        }))
        .child(diff_panel(DiffPanelRuntime(fake), key(), computed(|| true)))
}

#[derive(Clone, PartialEq, Props)]
struct PendingDiffProps {
    git_preview: bool,
}

#[component]
fn PendingDiffFixture(props: PendingDiffProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let shown = signal(true);
    let fake = Fake::new(Inputs {
        patch: None,
        pending: true,
        git_preview: props.git_preview,
        ..Inputs::default()
    });
    let reply = fake.clone();
    view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .child(text("Toggle test panel"))
                .on_press(move || {
                    shown.update(|shown| *shown = !*shown);
                }),
        )
        .child(
            nsh_base::button()
                .child(text("Complete diff request"))
                .on_press(move || {
                    let response = Rc::new(snapshot(&Inputs {
                        git_preview: props.git_preview,
                        ..Inputs::default()
                    }));
                    let requests = reply.sinks.borrow();
                    let request = requests.first().expect("the panel requested the diff");
                    let _ = request.unbounded_send(response);
                }),
        )
        .child(
            view()
                .flex_1()
                .app_class(move || t3_ui::theme::tw(if shown.get() { "flex" } else { "hidden" }))
                .child(diff_panel(
                    DiffPanelRuntime(fake),
                    key(),
                    computed(move || shown.get()),
                )),
        )
}

fn diff_reply_survives_hiding_the_panel(window: (f32, f32)) {
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::new::<PendingDiffFixture>(|| PendingDiffProps {
            git_preview: false,
        }))
    })
    .expect("pending diff fixture");
    app.wait_for("Loading checkpoint diff...")
        .expect("initial request is pending");
    app.press("role:button[Toggle test panel]")
        .expect("hide the panel");
    app.press("role:button[Complete diff request]")
        .expect("answer while hidden");
    app.press("role:button[Toggle test panel]")
        .expect("show the panel");
    app.wait_for("src/a.ts")
        .expect("the answered patch is shown");
    assert!(!app.screen().shows("Loading checkpoint diff..."));
}

#[test]
fn panels_diff_reply_survives_hiding_the_phone_panel() {
    diff_reply_survives_hiding_the_panel(PHONE);
}

#[test]
fn panels_diff_reply_survives_hiding_the_desktop_panel() {
    diff_reply_survives_hiding_the_panel(DESKTOP);
}

#[test]
fn panels_diff_revalidates_a_cached_git_reply_of_unknown_age() {
    let (mut app, _fixture) = start(
        DESKTOP,
        Inputs {
            git_preview: true,
            ..Inputs::default()
        },
    );
    app.wait_for("src/a.ts").expect("cached patch is shown");
    app.settle();
    assert_eq!(
        calls(),
        ["refresh"],
        "the cached answer still needs revalidation"
    );
}

#[test]
fn panels_diff_reopens_without_refresh_until_its_answer_is_ten_seconds_old() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        clock: nsh_engine::Clock::manual(std::time::UNIX_EPOCH),
        ..EngineConfig::new(Root::new::<PendingDiffFixture>(|| PendingDiffProps {
            git_preview: true,
        }))
    })
    .expect("pending Git preview fixture");
    app.wait_for("role:button[Toggle test panel]")
        .expect("panel fixture mounted");
    app.press("role:button[Toggle test panel]").expect("hide");
    app.press("role:button[Complete diff request]")
        .expect("answer the pending query");
    app.fast_forward(std::time::Duration::from_secs(9))
        .expect("advance the manual clock inside the revalidation floor");
    app.press("role:button[Toggle test panel]").expect("reopen");
    app.wait_for("src/a.ts").expect("reuse the observed patch");
    assert!(calls().is_empty(), "a fresh answer should not refresh");
    app.press("role:button[Toggle test panel]").expect("hide");
    app.fast_forward(std::time::Duration::from_secs(1))
        .expect("reach the revalidation floor");
    app.press("role:button[Toggle test panel]").expect("reopen");
    assert_eq!(calls(), ["refresh"], "the settled query is now stale");
}

pub fn start(window: (f32, f32), inputs: Inputs) -> (Headless, MutexGuard<'static, ()>) {
    let guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    *INPUTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(inputs);
    CALLS.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<PanelFixture>())
    };
    if window == DESKTOP {
        config.environment.os = nsh_core::platform::Os::Linux;
        config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    }
    let app = Headless::start(config).expect("diff panel fixture starts");
    (app, guard)
}

#[test]
fn a_turn_diff_shows_its_scope_totals_and_file_headers_at_both_sizes() {
    for window in [DESKTOP, PHONE] {
        let (mut app, _guard) = start(window, Inputs::default());
        app.wait_for("Latest turn").expect("scope label");
        app.wait_for("src/a.ts").expect("file header");
        app.wait_for("+2").expect("additions total");
        app.wait_for("-2").expect("deletions total");
    }
}

#[component]
fn CachedCheckpointDiff() -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let large_patch = |target| {
        (0..121)
            .map(|i| format!("diff --git a/{i}.rs b/{i}.rs\n@@ -1 +1 @@\n-old\n+added\n"))
            .chain(std::iter::once(format!(
                "diff --git a/{target} b/{target}\n@@ -1 +1 @@\n-old\n+revealed_line\n"
            )))
            .collect::<String>()
    };
    let mut first = Inputs {
        patch: Some(large_patch("src/first.rs").into()),
        ..Inputs::default()
    };
    first.turns.insert(
        0,
        TurnSummary {
            run_id: RunId("r2".into()),
            turn_count: 2,
            completed_at: "2026-11-14T11:00:00.000Z".into(),
        },
    );
    let mut second = Inputs {
        patch: Some(large_patch("src/second.rs").into()),
        selection: Selection::Turn {
            turn_id: RunId("r2".into()),
            file_path: Some("src/second.rs".into()),
            reveal_request_id: 2,
        },
        ..first.clone()
    };
    first.collapsed = snapshot(&first).file_keys.iter().cloned().collect();
    second.collapsed = snapshot(&second).file_keys.iter().cloned().collect();
    let fake = Fake::new(first);
    let switch = fake.clone();
    view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .child(text("Show cached checkpoint"))
                .on_press(move || {
                    *switch.inputs.borrow_mut() = second.clone();
                    switch.publish();
                }),
        )
        .child(diff_panel(DiffPanelRuntime(fake), key(), computed(|| true)))
}

#[test]
fn checkpoint_reveal_scrolls_on_a_cached_turn_switch_with_equal_totals() {
    let _guard = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<CachedCheckpointDiff>())
    })
    .expect("cached checkpoint fixture");
    app.wait_for("role:button[Diff scope: Turn 1]")
        .expect("the first checkpoint is selected");
    app.wait_for("text:0.rs")
        .expect("the top of the first patch is visible");
    assert!(!app.screen().shows("revealed_line"));
    app.press("role:button[Show cached checkpoint]")
        .expect("select the cached turn");
    app.wait_for("role:button[Diff scope: Latest turn]")
        .expect("the new checkpoint is selected");
    app.wait_for("text:revealed_line")
        .expect("reveal must wait for the new patch even when its totals match the old patch");
}

#[test]
fn the_empty_states_follow_the_web_order() {
    let cases: [(Inputs, &str); 4] = [
        (
            Inputs {
                thread: false,
                ..Default::default()
            },
            "Select a thread to inspect turn diffs.",
        ),
        (
            Inputs {
                repo: false,
                ..Default::default()
            },
            "Turn diffs are unavailable because this project is not a git repository.",
        ),
        (
            Inputs {
                patch: None,
                pending: true,
                ..Default::default()
            },
            "Loading checkpoint diff...",
        ),
        (
            Inputs {
                patch: Some("".into()),
                ..Default::default()
            },
            "No net changes in this selection.",
        ),
    ];
    for (inputs, expected) in cases {
        let (mut app, _guard) = start(DESKTOP, inputs);
        app.wait_for(expected).expect(expected);
    }
}

#[test]
fn folding_a_file_and_the_layout_toggle_go_through_the_client() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("file header");
    app.press("role:button[Collapse src/a.ts]")
        .expect("fold the file");
    app.wait_for("role:button[Expand src/a.ts]")
        .expect("folded header");
    assert!(calls().contains(&"toggle".to_owned()));
    app.press("role:button[Collapse all files]")
        .expect("collapse all");
    app.wait_for("role:button[Expand all files]")
        .expect("all folded");
    assert!(!app.screen().shows("keep"), "folded files show no rows");
    app.press("role:button[Split diff view]")
        .expect("split layout");
    assert!(calls().iter().any(|c| c == "layout:Split"));
}

#[test]
fn the_file_tree_lists_the_shown_files_and_reveals_one() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("role:button[Show file tree]")
        .expect("open the tree");
    app.wait_for("Files").expect("tree header");
    app.wait_for("a.test.ts").expect("tree row");
    assert!(calls().contains(&"tree:true".to_owned()));
    app.press("a.test.ts").expect("select a file");
    assert!(calls().contains(&"unfold".to_owned()));
}

#[test]
fn a_saved_review_comment_shows_under_its_line_and_deletes_through_the_client() {
    for window in [DESKTOP, PHONE] {
        let (mut app, _guard) = start(
            window,
            Inputs {
                comments: vec![CommentAnnotation {
                    id: "c1".into(),
                    side: Side::New,
                    line: 1,
                    range_label: "+11".into(),
                    text: "Why this?".into(),
                }],
                ..Default::default()
            },
        );
        app.wait_for("Why this?").expect("comment under its line");
        app.press("role:button[Delete comment]")
            .expect("delete the comment");
        assert!(calls().contains(&"remove:c1".to_owned()));
        app.settle();
        assert!(
            !app.screen().shows("Why this?"),
            "the deleted comment leaves the view"
        );
        assert!(app.screen().shows("src/a.ts"), "the diff stays");
    }
}

// Rule 7: hiding test files republishes the snapshot, which rebuilt the toggle before its save ran.
#[test]
fn hiding_test_files_saves_the_choice_after_the_toolbar_rebuilds() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("role:button[Hide test files]")
        .expect("hide test files");
    app.settle();
    assert!(calls().contains(&"tests:true".to_owned()));
    assert!(
        calls().contains(&"saved tests:true".to_owned()),
        "the save never ran: {:?}",
        calls()
    );
}

#[test]
fn an_inline_range_comment_has_keyboard_submit_and_cancel() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("text:10 >> nth=1").expect("start the range");
    app.hold_keys("Shift", true).expect("extend the selection");
    app.press("text:12 >> nth=1").expect("select three lines");
    app.hold_keys("Shift", false).expect("release Shift");
    app.press("role:button[Add comment]")
        .expect("add range comment");
    app.wait_for("⌘/Ctrl Enter to send")
        .expect("the keyboard hint");
    assert!(
        calls().contains(&"range:New:0-2".to_owned()),
        "{:?}",
        calls()
    );
    app.press_key("Escape").expect("cancel the draft");
    assert!(!app.screen().shows("⌘/Ctrl Enter to send"));
    app.press("text:11 >> nth=1").expect("select a line again");
    app.press("role:button[Add comment]")
        .expect("open editor again");
    app.type_text("id:review-comment-editor", "A line comment")
        .expect("the editor has focus");
    app.press_key("Ctrl+Enter")
        .expect("submit from the textarea");
    app.wait_for("A line comment").expect("saved annotation");
    assert!(calls().contains(&"comment:A line comment".to_owned()));
}

#[test]
fn a_saved_range_comment_has_only_delete() {
    let (mut app, _guard) = start(
        DESKTOP,
        Inputs {
            comments: vec![CommentAnnotation {
                id: "c1".into(),
                side: Side::New,
                line: 2,
                range_label: "10 to 12".into(),
                text: "Original range note".into(),
            }],
            ..Default::default()
        },
    );
    app.wait_for("Original range note").expect("saved comment");
    assert!(!app.screen().matches("role:button[Edit comment]").unwrap());
    assert!(!app.screen().matches("role:button[Save comment]").unwrap());
    app.press("role:button[Delete comment]").expect("delete it");
    app.wait_for_gone("Original range note", nsh_testing::WAIT)
        .expect("comment removed");
}

#[test]
fn a_refresh_that_removes_the_selected_lines_releases_the_comment_editor() {
    let (mut app, _guard) = start(
        DESKTOP,
        Inputs {
            git_preview: true,
            replacement_patch: Some(
                "diff --git a/src/a.ts b/src/a.ts\n@@ -10 +10 @@\n-original\n+replacement\n".into(),
            ),
            ..Default::default()
        },
    );
    app.wait_for("src/a.ts").expect("diff");
    app.press("text:10 >> nth=1").expect("start the range");
    app.hold_keys("Shift", true).expect("extend the selection");
    app.press("text:12 >> nth=1").expect("end the range");
    app.hold_keys("Shift", false).expect("release Shift");
    app.press("role:button[Add comment]").expect("open a draft");
    app.type_text("id:review-comment-editor", "Old selection")
        .expect("write a note");
    app.press("id:replace-diff-fixture")
        .expect("refresh the shown comparison");
    app.wait_for("replacement")
        .expect("same file with fewer lines");
    app.press("text:10 >> nth=1")
        .expect("select the replacement line");
    app.press("role:button[Add comment]")
        .expect("the replacement line can be annotated");
    assert_eq!(
        app.screen().input_text("id:review-comment-editor").unwrap(),
        Some("")
    );
}

#[test]
fn comment_editor_submits_with_command_enter_and_keeps_a_blank_draft_open() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("text:10 >> nth=1").expect("select a line");
    app.press("role:button[Add comment]")
        .expect("start a comment");
    app.press_key("Meta+Enter").expect("blank keyboard submit");
    assert!(app.screen().matches("id:review-comment-editor").unwrap());
    assert!(!calls().iter().any(|call| call.starts_with("comment:")));
    app.type_text("id:review-comment-editor", "Command Enter note")
        .expect("type");
    app.press_key("Meta+Enter").expect("submit");
    assert!(calls().contains(&"comment:Command Enter note".to_owned()));
}

fn gutter_child_count(app: &Headless, line: &str) -> usize {
    let number = app.screen().id(line).expect("gutter number");
    let nodes = app.screen().layout_nodes();
    let parent = |id| {
        nodes
            .iter()
            .find(|node| node.id == id)
            .expect("laid out gutter")
            .parent
    };
    let gutter_row = parent(parent(parent(number)));
    nodes
        .iter()
        .filter(|node| node.parent == gutter_row)
        .count()
}

#[test]
fn the_gutter_keeps_the_draft_selection_highlight_when_another_line_is_pressed() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    let selected = "text:10 >> nth=1";
    let before = gutter_child_count(&app, selected);
    app.press(selected).expect("select the first line");
    app.press("role:button[Add comment]").expect("open a draft");
    assert!(
        gutter_child_count(&app, selected) > before,
        "NSH mounted a selection tint"
    );
    let with_draft = gutter_child_count(&app, selected);
    app.press("text:12 >> nth=1")
        .expect("press a different line");
    assert_eq!(
        gutter_child_count(&app, selected),
        with_draft,
        "the selected tint remains"
    );
}

#[test]
fn an_open_editor_only_allows_one_draft() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("text:10 >> nth=1").expect("select a line");
    app.press("role:button[Add comment]").expect("open a draft");
    app.press("text:12 >> nth=1")
        .expect("try to select another line");
    assert!(!app.screen().matches("role:button[Add comment]").unwrap());
    app.press_key("Escape").expect("clear the first draft");
    app.press("text:12 >> nth=1")
        .expect("select a line after cancel");
    app.press("role:button[Add comment]")
        .expect("open the next draft");
    assert!(calls().contains(&"range:New:2-2".to_owned()));
}

#[test]
fn a_cross_side_shift_selection_cannot_start_a_narrowed_comment() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    app.press("text:11 >> nth=0")
        .expect("select a removed line");
    app.hold_keys("Shift", true).unwrap();
    app.press("text:11 >> nth=1")
        .expect("extend onto the added side");
    app.hold_keys("Shift", false).unwrap();
    assert!(!app.screen().matches("role:button[Add comment]").unwrap());
}

fn line_y(app: &Headless, selector: &str) -> Points {
    let id = app.screen().id(selector).expect("diff row element");
    app.screen()
        .layout_nodes()
        .into_iter()
        .find(|node| node.id == id)
        .expect("mounted diff row")
        .bounds
        .origin
        .y
}

#[test]
fn an_upward_drag_places_the_draft_and_saved_comment_on_the_top_line() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    let bottom = "text:12 >> nth=1";
    let dy = line_y(&app, "text:10 >> nth=1") - line_y(&app, bottom);
    app.drag(bottom, point(px(0.0), dy))
        .expect("drag up to line 10");
    app.press("role:button[Add comment]")
        .expect("open the upward selection");
    assert!(line_y(&app, "id:review-comment-editor") < line_y(&app, "text:new"));
    app.type_text("id:review-comment-editor", "Top line note")
        .expect("type");
    app.press_key("Ctrl+Enter").expect("submit");
    assert!(line_y(&app, "text:Top line note") < line_y(&app, "text:new"));
}

#[test]
fn a_drag_to_an_opposite_side_cannot_create_a_single_line_comment() {
    let (mut app, _guard) = start(DESKTOP, Inputs::default());
    app.wait_for("src/a.ts").expect("diff");
    let old = "text:11 >> nth=0";
    app.press(old)
        .expect("select the original line before dragging");
    let dy = line_y(&app, "text:11 >> nth=1") - line_y(&app, old);
    app.drag(old, point(px(0.0), dy))
        .expect("drag across the replacement");
    assert!(!app.screen().matches("role:button[Add comment]").unwrap());
}
