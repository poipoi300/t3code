//! Draft UI at its service boundary; production mounting waits for the composed client service.

use std::{cell::RefCell, rc::Rc};

use futures::{
    FutureExt, StreamExt, channel::mpsc, future::LocalBoxFuture, stream::LocalBoxStream,
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use t3_client::{
    navigation::{
        new_thread::{DraftSetupAction, DraftSetupView},
        palette_service::clipboard_html,
    },
    operations::ComposerDispatchMode,
    testing::FakePlatform,
    thread_views::composer::attachment_intake::{AttachmentSession, Capabilities},
    types::{EnvironmentId, ThreadKey},
    workspace::ProjectKey,
};
use t3_ui::{
    i18n::Text,
    screens::{
        composer::{model_picker::PickerProps, send::PrimaryActionState},
        new_thread::{self, DraftView, NewThreadClient, NewThreadRuntime, NewThreadView, Target},
    },
    state::nav::{Navigator, Route},
    theme,
};

use crate::support::{DESKTOP, PHONE};

static SETUP_REPLY: std::sync::Mutex<Option<futures::channel::oneshot::Sender<()>>> =
    std::sync::Mutex::new(None);

struct RejectedDraft {
    draft: RefCell<DraftView>,
    updates: mpsc::UnboundedSender<Rc<NewThreadView>>,
    receiver: RefCell<Option<mpsc::UnboundedReceiver<Rc<NewThreadView>>>>,
    calls: Signal<usize>,
    setup_requests: Signal<usize>,
    hold_setup: bool,
    files: Option<AttachmentSession>,
}

impl NewThreadClient for RejectedDraft {
    fn watch(&self, _: Target) -> LocalBoxStream<'static, Rc<NewThreadView>> {
        let initial = Rc::new(NewThreadView::Draft(Rc::new(self.draft.borrow().clone())));
        futures::stream::once(futures::future::ready(initial))
            .chain(self.receiver.borrow_mut().take().expect("one session"))
            .boxed_local()
    }
    fn retry(&self, _: Target) -> LocalBoxFuture<'static, Result<(), Text>> {
        futures::future::ready(Ok(())).boxed_local()
    }
    fn start_scratch(&self, _: Option<String>) -> LocalBoxFuture<'static, Result<(), Text>> {
        futures::future::ready(Ok(())).boxed_local()
    }
    fn select_project(
        &self,
        _: String,
        _: ProjectKey,
    ) -> LocalBoxFuture<'static, Result<(), Text>> {
        futures::future::ready(Ok(())).boxed_local()
    }
    fn set_prompt(&self, _: &str, prompt: String, cursor: usize) -> Result<u64, Text> {
        let mut draft = self.draft.borrow_mut();
        draft.prompt = prompt;
        draft.cursor = cursor;
        draft.revision += 1;
        self.updates
            .unbounded_send(Rc::new(NewThreadView::Draft(Rc::new(draft.clone()))))
            .expect("mounted session");
        Ok(draft.revision)
    }
    fn submit(
        &self,
        _: String,
        _: u64,
        _: ComposerDispatchMode,
    ) -> LocalBoxFuture<'static, Result<ThreadKey, Text>> {
        self.calls.update(|calls| *calls += 1);
        let error = Text::client_key("This connection cannot add projects.");
        let mut draft = self.draft.borrow_mut();
        draft.banner = Some(error.clone());
        self.updates
            .unbounded_send(Rc::new(NewThreadView::Draft(Rc::new(draft.clone()))))
            .expect("mounted session");
        futures::future::ready(Err(error)).boxed_local()
    }
    fn act_on_draft_setup(
        &self,
        id: String,
        snapshot: Rc<t3_contracts::worktree_setup::WorktreeSetupSnapshot>,
        action: DraftSetupAction,
    ) -> LocalBoxFuture<'static, Result<(), Text>> {
        self.setup_requests.update(|count| *count += 1);
        if action == DraftSetupAction::Cancel {
            return futures::future::ready(Err(Text::client_key(
                t3_client::ClientError::DeliveryUnknown.to_string(),
            )))
            .boxed_local();
        }
        let mut draft = self.draft.borrow_mut();
        assert_eq!(id, draft.id);
        let setup = draft.setup.as_mut().expect("setup was offered");
        if !Rc::ptr_eq(&snapshot, &setup.snapshot) {
            return futures::future::ready(Err(Text::client_key(
                t3_client::ClientError::SessionChanged.to_string(),
            )))
            .boxed_local();
        }
        let failed = Rc::make_mut(&mut setup.snapshot);
        failed.phase = t3_contracts::worktree_setup::WorktreeSetupPhase::Failed;
        failed.error = Some("Fetch authentication failed".into());
        setup.can_cancel = false;
        let gate = if self.hold_setup {
            draft.banner = Some(Text::client_key("Fetch authentication failed"));
            let (reply, gate) = futures::channel::oneshot::channel();
            *SETUP_REPLY.lock().expect("setup reply lock is healthy") = Some(reply);
            Some(gate)
        } else {
            None
        };
        let view = Rc::new(NewThreadView::Draft(Rc::new(draft.clone())));
        let updates = self.updates.clone();
        async move {
            let failure = if let Some(gate) = gate {
                gate.await.expect("release the setup reply");
                Text::client_key("Fetch authentication failed")
            } else {
                Text::client_key(t3_client::ClientError::DeliveryUnknown.to_string())
            };
            updates.unbounded_send(view).expect("mounted session");
            Err(failure)
        }
        .boxed_local()
    }
    fn attachments(&self, _: &str) -> Option<AttachmentSession> {
        self.files.clone()
    }
    fn model_picker(&self, _: &str) -> Option<PickerProps> {
        None
    }
}

#[derive(Clone, PartialEq, Props)]
struct HarnessProps {
    denied: bool,
    /// Whether the draft can take files.
    files: bool,
    worktree: bool,
    hold_setup: bool,
}

/// A draft's attachment intake on an environment that stages large files.
fn staging() -> AttachmentSession {
    let session = AttachmentSession::new(
        Rc::new(FakePlatform::default()),
        Rc::new(RefCell::new(
            serde_json::json!({"draftsByThreadKey":{"saved":{"prompt":""}}}),
        )),
        "saved".into(),
        EnvironmentId("env".into()),
    );
    session.set_connection(
        Capabilities {
            known: true,
            uploads: true,
            max_file_bytes: Some(1 << 20),
        },
        None,
    );
    session
}

#[component]
fn Harness(props: HarnessProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Draft("saved".into())));
    let calls = signal(0usize);
    let setup_requests = signal(0usize);
    let (updates, receiver) = mpsc::unbounded();
    provide_context(NewThreadRuntime(Rc::new(RejectedDraft {
        draft: RefCell::new(DraftView {
            id: "saved".into(),
            prompt: "Retain this draft".into(),
            cursor: 17,
            revision: 1,
            project: None,
            project_title: None,
            projects: vec![],
            is_scratch: true,
            can_start_scratch: false,
            editable: true,
            actions: PrimaryActionState {
                can_operate_thread: !props.denied,
                has_sendable_content: true,
                ..Default::default()
            },
            banner: None,
            setup: props.worktree.then(|| DraftSetupView {
                snapshot: Rc::new(serde_json::from_value(serde_json::json!({
                    "threadId":"reserved","phase":"running","startedAt":"2026-10-26T12:00:00.000Z",
                    "endedAt":null,"branch":"t3/feature","baseRef":"main","worktreePath":null,
                    "setupScript":null,"stages":[{"id":"fetch","status":"running","startedAt":null,
                    "endedAt":null,"percent":null,"detail":null,"tail":[]}],"error":null,"sequence":1
                })).expect("running setup")),
                can_cancel: true,
            }),
        }),
        updates,
        receiver: RefCell::new(Some(receiver)),
        calls,
        setup_requests,
        hold_setup: props.hold_setup,
        files: props.files.then(staging),
    })));
    let keys = t3_ui::keys::bindings::Keybindings::attach(
        t3_client::ClientStore::default(),
        signal(Vec::new()),
        signal(None),
    );
    provide_context(keys);
    let shortcuts = super::sh_keys::register_editable_focus_probe(keys);
    // The sized wrapper keeps the screen's full height; the provider itself is only a fragment.
    t3_ui::keys::bindings::keyboard_events(
        keys,
        view()
            .w_full()
            .h_full()
            .child(t3_ui::ui::toast::toast_provider(
                view()
                    .w_full()
                    .h_full()
                    .child(new_thread::screen(Some("saved")))
                    .child(text(move || format!("Submission calls: {}", calls.get())))
                    .child(text(move || {
                        format!("Setup requests: {}", setup_requests.get())
                    }))
                    .child(text(move || {
                        format!("Shortcut presses {}", shortcuts.get())
                    })),
                t3_ui::ui::toast::Position::TopRight,
            )),
    )
}

fn start(window: (f32, f32), denied: bool) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::new::<Harness>(move || HarnessProps {
            denied,
            files: false,
            worktree: false,
            hold_setup: false,
        }))
    })
    .expect("draft harness")
}

#[test]
fn editable_focus_new_thread_prompt() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut app = start(DESKTOP, false);
    app.wait_for("Shortcut presses 0").expect("fixture");
    app.press_key("x").expect("unfocused shortcut");
    app.wait_for("Shortcut presses 1")
        .expect("shortcut fired outside editor");
    app.type_text("id:composer-editor", "")
        .expect("focus prompt");
    app.press_keys(&["x", "z", "2"]).expect("type into prompt");
    assert!(app.shows("Shortcut presses 1"));
    assert_eq!(
        app.screen().input_text("id:composer-editor"),
        Ok(Some("xz2"))
    );
}

#[test]
fn draft_shows_live_setup_and_keeps_the_action_result_after_the_card_updates() {
    for (width, height) in [DESKTOP, PHONE] {
        let mut app = Headless::start(EngineConfig {
            ui_sets: t3_ui::registries(),
            viewport: size(px(width), px(height)),
            ..EngineConfig::new(Root::new::<Harness>(|| HarnessProps {
                denied: false,
                files: false,
                worktree: true,
                hold_setup: false,
            }))
        })
        .expect("draft setup harness");
        app.wait_for("Fetch base branch")
            .expect("live stage on the draft");
        app.press("role:button[Work locally]")
            .expect("request fallback");
        app.wait_for("Worktree setup failed")
            .expect("terminal phase is visible");
        app.wait_for("Fetch authentication failed")
            .expect("setup error");
        app.wait_for("Connection lost. The change may not have applied.")
            .expect("pending action survives the card update");
        assert_eq!(app.screen().count("role:button[Work locally]"), Ok(0));
        assert_eq!(app.screen().count("role:button[Cancel]"), Ok(0));
    }
}

#[test]
fn a_large_copy_of_chips_pastes_into_a_draft_as_text() {
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<Harness>(|| HarnessProps {
            denied: false,
            files: true,
            worktree: false,
            hold_setup: false,
        }))
    })
    .expect("draft harness");
    app.wait_for("Retain this draft").expect("saved draft");
    let text = format!(
        "{}[Box](t3-context://v1/environment/environment_box)",
        "word ".repeat(8_000)
    );
    let fragment = serde_json::json!({"version":1,"source":{"environmentId":"env"},"records":[
        {"version":1,"kind":"environment","contextId":"environment_box","label":"Box",
            "environmentId":"box"}]});
    let mut copied = nsh_core::PasteEvent::default();
    copied.html = clipboard_html(&text, &fragment.to_string());
    copied.text = text;
    app.paste("id:composer-editor", &copied).expect("paste");
    app.settle();
    assert!(
        !app.screen().shows("pasted-text.txt"),
        "copied chips are not a file: {:?}",
        app.screen().texts()
    );
    // The same text without them is one.
    copied.html = String::new();
    app.paste("id:composer-editor", &copied).expect("paste");
    app.wait_for("text:pasted-text.txt")
        .expect("a plain large paste is a file");
}

#[test]
fn a_rejected_creation_preserves_the_composer_and_its_prompt_at_both_sizes() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, false);
        app.wait_for("Retain this draft")
            .expect("saved client draft restored");
        app.press("role:button[Submit message]")
            .expect("submit through CMP-SEND");
        app.wait_for("This connection cannot add projects.")
            .expect("rejection shown");
        assert_eq!(
            app.screen()
                .count("text:This connection cannot add projects."),
            Ok(1)
        );
        assert!(app.screen().shows("Retain this draft"));
        assert!(app.screen().shows("Submission calls: 1"));
        app.type_text("id:composer-editor", " and my edits")
            .expect("editor remains usable");
        app.wait_for("and my edits")
            .expect("typing survives rejection");
    }
}

#[test]
fn a_denied_creation_cannot_submit_and_keeps_the_saved_prompt() {
    for window in [DESKTOP, PHONE] {
        let mut app = start(window, true);
        app.wait_for("Retain this draft").expect("saved draft");
        let _ = app.press("role:button[Submit message]");
        assert!(app.screen().shows("Submission calls: 0"));
        assert!(app.screen().shows("Retain this draft"));
    }
}

#[test]
fn a_draft_composer_says_when_a_paste_was_left_out() {
    let mut app = start(DESKTOP, false);
    app.wait_for("Retain this draft").expect("saved draft");
    let mut text_left_out = nsh_core::PasteEvent::default();
    text_left_out.dropped.text = true;
    app.paste("id:composer-editor", &text_left_out)
        .expect("paste");
    app.wait_for("Pasted text is too large for this message")
        .expect("the text toast");
    let mut files_left_out = nsh_core::PasteEvent::default();
    files_left_out.dropped.files = 1;
    app.paste("id:composer-editor", &files_left_out)
        .expect("paste");
    app.wait_for("Some pasted files were left out")
        .expect("the files toast");
    assert!(app.screen().shows("Retain this draft"));
}

use new_thread::{Destination, LinkAction, LinkChoice};
const LINK_QUERY: &str = "?prompt=123&repo=owner%2Frepo";
fn choice_label(action: LinkAction) -> &'static str {
    match action {
        LinkAction::CloneRepository => "Clone owner/repo",
        LinkAction::UseWithoutProject => "Use without project",
        LinkAction::CheckoutPullRequest => "Check out",
        LinkAction::ReplaceDraft => "Replace draft",
    }
}
fn unused<T: 'static>() -> LocalBoxFuture<'static, Result<T, Text>> {
    futures::future::ready(Err(Text::content("Unused test operation"))).boxed_local()
}
struct LinkFake {
    action: LinkAction,
    disabled: bool,
    success: bool,
    opened: bool,
    calls: Signal<usize>,
}
impl NewThreadClient for LinkFake {
    fn watch(&self, _: Target) -> LocalBoxStream<'static, Rc<NewThreadView>> {
        if self.opened {
            return futures::stream::once(futures::future::ready(Rc::new(
                NewThreadView::LinkOpened,
            )))
            .chain(futures::stream::pending())
            .boxed_local();
        }
        futures::stream::once(futures::future::ready(Rc::new(NewThreadView::LinkChoice {
            title: Text::content("Source link"),
            message: Text::content("Read before sending"),
            choices: vec![LinkChoice {
                action: self.action,
                label: Text::content(choice_label(self.action)),
                disabled_reason: self.disabled.then(|| Text::content("Checking out...")),
            }],
        })))
        .chain(futures::stream::pending())
        .boxed_local()
    }
    fn retry(&self, target: Target) -> LocalBoxFuture<'static, Result<(), Text>> {
        if self.opened {
            assert_eq!(target, Target::Link(LINK_QUERY.into()));
            self.calls.update(|calls| *calls += 1);
            return futures::future::ready(Err(Text::content("Reopen failed"))).boxed_local();
        }
        unused()
    }
    fn start_scratch(&self, _: Option<String>) -> LocalBoxFuture<'static, Result<(), Text>> {
        unused()
    }
    fn select_project(
        &self,
        _: String,
        _: ProjectKey,
    ) -> LocalBoxFuture<'static, Result<(), Text>> {
        unused()
    }
    fn set_prompt(&self, _: &str, _: String, _: usize) -> Result<u64, Text> {
        Err(Text::content("Unused test operation"))
    }
    fn submit(
        &self,
        _: String,
        _: u64,
        _: ComposerDispatchMode,
    ) -> LocalBoxFuture<'static, Result<ThreadKey, Text>> {
        unused()
    }
    fn attachments(&self, _: &str) -> Option<AttachmentSession> {
        None
    }
    fn model_picker(&self, _: &str) -> Option<PickerProps> {
        None
    }
    fn link_action(
        &self,
        search: String,
        action: LinkAction,
    ) -> LocalBoxFuture<'static, Result<Option<Destination>, Text>> {
        assert_eq!(search, LINK_QUERY);
        assert_eq!(action, self.action);
        self.calls.update(|calls| *calls += 1);
        futures::future::ready(if self.success {
            Ok(Some(Destination::Draft("created".into())))
        } else {
            Err(Text::content("Choice rejected"))
        })
        .boxed_local()
    }
}
#[derive(Clone, PartialEq, Props)]
struct LinkHarnessProps {
    action: String,
    disabled: bool,
    success: bool,
    opened: bool,
}
#[component]
fn LinkHarness(props: LinkHarnessProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let nav = Navigator::new(Route::NewThread);
    provide_context(nav);
    let requests = signal(Vec::new());
    if props.success {
        use t3_ui::state::url::{Location, UrlState};
        let (sender, receiver) = mpsc::unbounded();
        UrlState::install(
            Location::parse(&format!("/new{LINK_QUERY}")),
            nav,
            Rc::new(LinkUrls {
                sender,
                receiver: RefCell::new(Some(receiver)),
                requests,
            }),
        );
    }
    let calls = signal(0usize);
    provide_context(NewThreadRuntime(Rc::new(LinkFake {
        action: [
            LinkAction::CloneRepository,
            LinkAction::UseWithoutProject,
            LinkAction::CheckoutPullRequest,
            LinkAction::ReplaceDraft,
        ]
        .into_iter()
        .find(|action| choice_label(*action) == props.action)
        .expect("known fixture action"),
        disabled: props.disabled,
        success: props.success,
        opened: props.opened,
        calls,
    })));
    view()
        .w_full()
        .h_full()
        .child(new_thread::new_thread_link_route(LINK_QUERY))
        .child(text(move || format!("Link actions: {}", calls.get())))
        .child(text(move || {
            format!("Link URL requests: {:?}", requests.get())
        }))
}
#[test]
fn every_link_choice_delegates_raw_search_and_respects_the_latest_disabled_state() {
    for action in [
        LinkAction::CloneRepository,
        LinkAction::UseWithoutProject,
        LinkAction::CheckoutPullRequest,
        LinkAction::ReplaceDraft,
    ] {
        for window in [DESKTOP, PHONE] {
            for disabled in [false, true] {
                let mut app = Headless::start(EngineConfig {
                    ui_sets: t3_ui::registries(),
                    viewport: size(px(window.0), px(window.1)),
                    ..EngineConfig::new(Root::new::<LinkHarness>(move || LinkHarnessProps {
                        action: choice_label(action).into(),
                        disabled,
                        success: false,
                        opened: false,
                    }))
                })
                .expect("link harness");
                app.wait_for("Source link").expect("client choice");
                let _ = app.press(&format!("role:button[{}]", choice_label(action)));
                if disabled {
                    assert!(app.screen().shows("Link actions: 0"));
                } else {
                    app.wait_for("Choice rejected").expect("typed rejection");
                    assert!(app.screen().shows("Link actions: 1"));
                }
                assert!(app.screen().shows("Source link"));
            }
        }
    }
}

use t3_ui::state::url::{RoutePolicy, UrlClient, UrlRequest, UrlSnapshot};
struct LinkUrls {
    sender: mpsc::UnboundedSender<UrlSnapshot>,
    receiver: RefCell<Option<mpsc::UnboundedReceiver<UrlSnapshot>>>,
    requests: Signal<Vec<UrlRequest>>,
}
fn link_url(path: String) -> UrlSnapshot {
    UrlSnapshot {
        path,
        history_index: 0,
        entry_key: None,
        can_go_back: false,
        can_go_forward: false,
        policy: Some(RoutePolicy {
            authenticated_or_hosted: true,
            ..Default::default()
        }),
    }
}
impl UrlClient for LinkUrls {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
        futures::stream::once(futures::future::ready(link_url(format!(
            "/new{LINK_QUERY}"
        ))))
        .chain(self.receiver.borrow_mut().take().expect("one URL observer"))
        .boxed_local()
    }
    fn navigate(&self, request: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
        self.requests
            .update(|requests| requests.push(request.clone()));
        if let UrlRequest::Push(path) | UrlRequest::Replace(path) = request {
            self.sender
                .unbounded_send(link_url(path))
                .expect("URL listener");
        }
        futures::future::ready(Ok(())).boxed_local()
    }
}
#[test]
fn an_accepted_link_replaces_its_url_instead_of_trapping_back_navigation() {
    for window in [DESKTOP, PHONE] {
        let mut app = Headless::start(EngineConfig {
            ui_sets: t3_ui::registries(),
            viewport: size(px(window.0), px(window.1)),
            ..EngineConfig::new(Root::new::<LinkHarness>(|| LinkHarnessProps {
                action: choice_label(LinkAction::ReplaceDraft).into(),
                disabled: false,
                success: true,
                opened: false,
            }))
        })
        .expect("link URL harness");
        app.wait_for("Source link").expect("replacement choice");
        app.press("role:button[Replace draft]")
            .expect("accept prompt");
        app.wait_for(r#"Link URL requests: [Replace("/draft/created")]"#)
            .expect("replace the source URL");
    }
}

#[test]
fn an_opened_link_exposes_the_source_reopen_action_and_retains_a_failure() {
    for window in [DESKTOP, PHONE] {
        let mut app = Headless::start(EngineConfig {
            ui_sets: t3_ui::registries(),
            viewport: size(px(window.0), px(window.1)),
            ..EngineConfig::new(Root::new::<LinkHarness>(|| LinkHarnessProps {
                action: choice_label(LinkAction::ReplaceDraft).into(),
                disabled: false,
                success: false,
                opened: true,
            }))
        })
        .expect("opened link harness");
        app.wait_for("This link is open")
            .expect("opened entry view");
        app.press("role:button[Open it again]")
            .expect("explicit reopen");
        app.wait_for("Reopen failed").expect("reopen error");
        assert!(app.screen().shows("Link actions: 1"));
    }
}

/// A draft whose project choice and scratch start answer only when the test says so, as server
/// replies arriving after the picker closed or the draft changed.
struct SlowDraft {
    draft: RefCell<DraftView>,
    updates: mpsc::UnboundedSender<Rc<NewThreadView>>,
    receiver: RefCell<Option<mpsc::UnboundedReceiver<Rc<NewThreadView>>>>,
    answers: Rc<RefCell<Vec<futures::channel::oneshot::Sender<()>>>>,
    started: Signal<usize>,
}
impl SlowDraft {
    fn answer_later(&self, message: String) -> LocalBoxFuture<'static, Result<(), Text>> {
        let (sender, answered) = futures::channel::oneshot::channel();
        self.answers.borrow_mut().push(sender);
        let started = self.started;
        async move {
            started.update(|n| *n += 1);
            let _ = answered.await;
            Err(Text::content(message))
        }
        .boxed_local()
    }
}
fn slow_project(id: &str) -> ProjectKey {
    ProjectKey {
        environment: t3_client::types::EnvironmentId("env".into()),
        project: t3_client::types::ProjectId(id.into()),
    }
}
impl NewThreadClient for SlowDraft {
    fn watch(&self, _: Target) -> LocalBoxStream<'static, Rc<NewThreadView>> {
        let initial = Rc::new(NewThreadView::Draft(Rc::new(self.draft.borrow().clone())));
        futures::stream::once(futures::future::ready(initial))
            .chain(self.receiver.borrow_mut().take().expect("one session"))
            .boxed_local()
    }
    fn retry(&self, _: Target) -> LocalBoxFuture<'static, Result<(), Text>> {
        unused()
    }
    fn start_scratch(&self, _: Option<String>) -> LocalBoxFuture<'static, Result<(), Text>> {
        self.answer_later("scratch answered".into())
    }
    fn select_project(
        &self,
        _: String,
        project: ProjectKey,
    ) -> LocalBoxFuture<'static, Result<(), Text>> {
        self.answer_later(format!("{} answered", project.project.0))
    }
    fn set_prompt(&self, _: &str, prompt: String, cursor: usize) -> Result<u64, Text> {
        let mut draft = self.draft.borrow_mut();
        draft.prompt = prompt;
        draft.cursor = cursor;
        draft.revision += 1;
        let _ = self
            .updates
            .unbounded_send(Rc::new(NewThreadView::Draft(Rc::new(draft.clone()))));
        Ok(draft.revision)
    }
    fn submit(
        &self,
        _: String,
        _: u64,
        _: ComposerDispatchMode,
    ) -> LocalBoxFuture<'static, Result<ThreadKey, Text>> {
        unused()
    }
    fn attachments(&self, _: &str) -> Option<AttachmentSession> {
        None
    }
    fn model_picker(&self, _: &str) -> Option<PickerProps> {
        None
    }
    fn link_action(
        &self,
        _: String,
        _: LinkAction,
    ) -> LocalBoxFuture<'static, Result<Option<Destination>, Text>> {
        unused()
    }
}
#[component]
fn SlowDraftHarness() -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    provide_context(Navigator::new(Route::Draft("saved".into())));
    let started = signal(0usize);
    let answers = Rc::new(RefCell::new(Vec::new()));
    let (updates, receiver) = mpsc::unbounded();
    provide_context(NewThreadRuntime(Rc::new(SlowDraft {
        draft: RefCell::new(DraftView {
            id: "saved".into(),
            prompt: String::new(),
            cursor: 0,
            revision: 1,
            project: Some(slow_project("first")),
            project_title: Some("First project".into()),
            projects: vec![
                new_thread::ProjectChoice {
                    key: slow_project("first"),
                    title: "First project".into(),
                    environment_label: None,
                },
                new_thread::ProjectChoice {
                    key: slow_project("second"),
                    title: "Second project".into(),
                    environment_label: None,
                },
            ],
            is_scratch: false,
            can_start_scratch: true,
            editable: true,
            actions: PrimaryActionState::default(),
            banner: None,
            setup: None,
        }),
        updates,
        receiver: RefCell::new(Some(receiver)),
        answers: answers.clone(),
        started,
    })));
    view()
        .w_full()
        .h_full()
        .child(
            nsh_base::button()
                .accessibility_label(Some("Answer the pending requests".into()))
                .child(text("Answer the pending requests"))
                .on_press(move || {
                    for sender in answers.borrow_mut().drain(..) {
                        let _ = sender.send(());
                    }
                }),
        )
        .child(text(move || format!("Requests started: {}", started.get())))
        .child(new_thread::screen(Some("saved")))
}
fn slow_draft(window: (f32, f32)) -> Headless {
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(window.0), px(window.1)),
        ..EngineConfig::new(Root::of::<SlowDraftHarness>())
    })
    .expect("slow draft harness");
    app.wait_for("role:button[Choose a project]")
        .expect("project trigger");
    app
}
// Rule 7: the picker closes on the press and the draft changes while the choice is pending.
#[test]
fn a_project_choice_answered_after_the_picker_closed_still_reports() {
    for window in [DESKTOP, PHONE] {
        let mut app = slow_draft(window);
        app.press("role:button[Choose a project]")
            .expect("open the picker");
        app.press("role:button[Second project]")
            .expect("choose another project");
        app.wait_for("Requests started: 1")
            .expect("the choice reached the client");
        app.wait_for_gone("role:button[Second project]", nsh_testing::WAIT)
            .expect("the picker closed");
        app.type_text("id:composer-editor", "typed while pending")
            .expect("type in the draft");
        app.press("role:button[Answer the pending requests]")
            .expect("the client answers");
        app.wait_for("second answered")
            .unwrap_or_else(|error| panic!("answer lost at {window:?}: {error}"));
    }
}
// Rule 7 and defect 3: typing changes the draft, which rebuilt the scratch button's region.
#[test]
fn starting_without_a_project_reports_its_answer_after_the_draft_changed() {
    for window in [DESKTOP, PHONE] {
        let mut app = slow_draft(window);
        app.press("role:button[or start without a project]")
            .expect("start without a project");
        app.wait_for("Requests started: 1")
            .expect("the start reached the client");
        app.type_text("id:composer-editor", "typed while pending")
            .expect("type in the draft");
        app.press("role:button[Answer the pending requests]")
            .expect("the client answers");
        app.wait_for("scratch answered")
            .unwrap_or_else(|error| panic!("answer lost at {window:?}: {error}"));
    }
}

#[test]
fn draft_cancel_is_silent_and_a_double_press_reports_one_setup_failure() {
    let mut app = Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::new::<Harness>(|| HarnessProps {
            denied: false,
            files: false,
            worktree: true,
            hold_setup: true,
        }))
    })
    .expect("draft setup harness");
    app.wait_for("Fetch base branch").unwrap();
    app.press("role:button[Cancel]").unwrap();
    app.wait_for("Setup requests: 1").unwrap();
    assert!(
        !app.screen()
            .shows(&t3_client::ClientError::DeliveryUnknown.to_string())
    );
    app.press("role:button[Work locally]").unwrap();
    app.wait_for("Setup requests: 2").unwrap();
    app.press("role:button[Work locally]").unwrap();
    assert!(app.screen().shows("Setup requests: 2"));
    assert!(
        !app.screen()
            .shows(&t3_client::ClientError::SessionChanged.to_string())
    );
    SETUP_REPLY
        .lock()
        .expect("setup reply lock is healthy")
        .take()
        .unwrap()
        .send(())
        .unwrap();
    app.wait_for("Fetch authentication failed").unwrap();
    assert_eq!(
        app.screen().count("text:Fetch authentication failed"),
        Ok(1)
    );
}

#[component]
fn DraftStashFixture() -> impl IntoElement {
    use serde_json::json;
    use t3_client::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        testing::environment::FakeEnvironment,
        thread_views::composer::target::ComposerTarget,
        types::ThreadId,
    };
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    use t3_ui::{
        keys::bindings::{Keybindings, keyboard_events},
        runtime::{
            Rt, backend::Unavailable, host::Choice, services::navigation::new_thread_runtime,
        },
        ui::toast::{Position, toast_provider},
    };

    const ID: &str = "draft-stash-id";
    theme::install(&Default::default());
    let store = ClientStore::default();
    provide_context(Rt::new(
        store.clone(),
        Rc::new(Unavailable("fixture".into())),
        Choice::Demo,
    ));
    provide_context(Navigator::new(Route::Draft(ID.into())));
    let keys = Keybindings::attach(store.clone(), signal(vec![]), signal(None));
    provide_context(keys);
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    let runtime = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    provide_context(new_thread_runtime(&runtime));

    let draft_prompt = signal(String::new());
    let drafts = runtime.composer_drafts();
    let mut changes = drafts.changes();
    spawn(async move {
        while changes.next().await.is_some() {
            draft_prompt.set(drafts.view_key(ID).prompt.to_string());
        }
    });
    let ready = signal(false);
    spawn(async move {
        let drafts = runtime.composer_drafts();
        drafts.load().await.expect("load drafts");
        let thread = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("existing".into()),
        };
        let stash = runtime.prompt_stash(ComposerTarget::Thread(thread.clone()));
        let mut changes = stash.changes();
        while !stash.snapshot().can_stash {
            changes.next().await.expect("stash loaded");
        }
        drafts
            .set_prompt(&thread, "From a thread".into(), 13)
            .expect("type in the thread draft");
        stash.stash_current().await.expect("stash from the thread");

        // An existing unpromoted draft may have content but no logical-project mapping.
        drafts
            .update(|document| {
                document["draftThreadsByThreadKey"][ID] = json!({
                    "threadId": "reserved", "environmentId": "env", "projectId": "project",
                    "createdAt": "2025-01-01T00:00:00.000Z"
                });
                Ok(())
            })
            .expect("seed draft session");
        drafts
            .set_prompt_key(ID, "Existing draft".into(), 14)
            .expect("seed prompt");
        drafts.flush().await.expect("save draft");
        ready.set(true);
    });
    keyboard_events(
        keys,
        view().w_full().h_full().child(toast_provider(
            view()
                .w_full()
                .h_full()
                .child(dynamic(move || {
                    ready
                        .get()
                        .then(|| untracked(|| new_thread::screen(Some(ID))))
                }))
                .child(text(move || {
                    format!("Draft contents {:?}", draft_prompt.get())
                })),
            Position::TopRight,
        )),
    )
}

fn draft_stash_app() -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<DraftStashFixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    Headless::start(config).expect("new-thread stash harness")
}

#[test]
fn new_thread_stash_badge_shows_shared_entries_and_restores_into_the_draft() {
    let mut app = draft_stash_app();
    let editor = "id:composer-editor";
    let badge = "role:button[Stashed prompts: 1. Open stash.]";
    app.wait_for(editor).expect("draft is mounted");
    app.wait_for(r#"Draft contents "Existing draft""#)
        .expect("draft contents loaded");
    app.wait_for(badge)
        .expect("thread's stash entry is visible");
    app.press(badge).expect("open the shared stash");
    app.press("role:button[Restore stashed prompt: From a thread]")
        .expect("restore into the new thread");
    app.wait_for_gone(badge, std::time::Duration::from_secs(5))
        .expect("shared entry consumed");
    app.wait_for(r#"Draft contents "Existing draft\n\nFrom a thread""#)
        .expect("restore appends to the draft");
    assert!(!app.screen().matches("role:button[Close stash]").unwrap());
}

#[test]
fn new_thread_stash_shortcut_parks_the_editor_and_restores_it_again() {
    let mut app = draft_stash_app();
    let editor = "id:composer-editor";
    let one = "role:button[Stashed prompts: 1. Open stash.]";
    let two = "role:button[Stashed prompts: 2. Open stash.]";
    app.wait_for(editor).expect("draft is mounted");
    app.type_text(editor, "").expect("focus the draft editor");
    app.press_key("mod+s").expect("stash the draft");
    app.wait_for(two).expect("editing shortcut parks the draft");
    app.wait_for(r#"Draft contents """#)
        .expect("stashing clears the draft");

    app.press_key("mod+s")
        .expect("open the stash from the empty draft");
    app.wait_for("role:button[Close stash]")
        .expect("shortcut opens the drawer");
    app.press_key("enter")
        .expect("restore the highlighted prompt");
    app.wait_for(one).expect("the entry is consumed");
    app.wait_for(r#"Draft contents "Existing draft""#)
        .expect("keyboard restore fills the draft again");
}

#[test]
fn new_thread_stash_shortcut_works_with_the_model_picker_open() {
    let mut app = draft_stash_app();
    app.wait_for(r#"Draft contents "Existing draft""#)
        .expect("draft composer is loaded");
    app.press("Choose model").expect("open the model picker");
    app.settle();
    app.press_key("mod+s").expect("press Mod+S");
    app.wait_for("role:button[Stashed prompts: 2. Open stash.]")
        .expect("stash shortcut works outside the editor");
}
