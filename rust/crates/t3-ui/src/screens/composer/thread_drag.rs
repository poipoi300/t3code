//! Window-scoped pointer drag handoff for the composer, following threadContextDrag.ts.

use std::cell::RefCell;

use futures::{StreamExt, channel::mpsc};
use nsh_core::prelude::*;
use t3_client::{
    thread_views::composer::context_records::parse_thread_drag_payload, types::ThreadKey,
};

pub use t3_client::thread_views::composer::context_records::thread_drag_payload;

use crate::{
    runtime::tasks::watch,
    state::nav::{Navigator, Route},
    theme::tw,
    ui::icon::{Icon, icon_with_class},
};

#[derive(Clone, PartialEq)]
struct Ghost {
    position: Point<Points>,
    title: String,
    count: usize,
}

#[derive(Clone)]
enum DragEvent {
    Move(Ghost),
    Drop(Point<Points>, String),
    End,
}

struct Listener {
    id: u64,
    window: Signal<Vec<Route>>,
    events: mpsc::UnboundedSender<DragEvent>,
}

thread_local! {
    static LISTENERS: RefCell<Vec<Listener>> = const { RefCell::new(Vec::new()) };
    static NEXT_LISTENER: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Capture this handle under the source's window before wiring its pointer callbacks.
#[derive(Clone, Copy)]
pub struct ThreadContextDrag(Navigator);

impl ThreadContextDrag {
    pub fn here() -> Option<Self> {
        use_context::<Navigator>().map(Self)
    }

    pub fn move_to(self, position: Point<Points>, title: String, count: usize) {
        self.send(DragEvent::Move(Ghost {
            position,
            title,
            count,
        }));
    }

    pub fn drop_at(self, position: Point<Points>, payload: String) {
        self.send(DragEvent::Drop(position, payload));
    }

    pub fn end(self) {
        self.send(DragEvent::End);
    }

    fn send(self, event: DragEvent) {
        LISTENERS.with_borrow_mut(|listeners| {
            listeners.retain(|listener| {
                listener.window != self.0.stack
                    || listener.events.unbounded_send(event.clone()).is_ok()
            });
        });
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ThreadContextDropTarget {
    over: Signal<bool>,
    ghost: Signal<Option<Ghost>>,
}

impl ThreadContextDropTarget {
    pub(crate) fn attach(
        element: ElementRef,
        key: ThreadKey,
        on_drop: impl Fn(Vec<ThreadKey>) + 'static,
    ) -> Self {
        let target = Self {
            over: signal(false),
            ghost: signal(None),
        };
        let Some(drag) = ThreadContextDrag::here() else {
            return target;
        };
        let active = move || match drag.0.top() {
            Route::Thread(current) | Route::ThreadPanel(current, _) => current == key,
            _ => false,
        };
        let active = computed(active);
        let (events, mut pending) = mpsc::unbounded();
        let id = NEXT_LISTENER.with(|next| {
            let id = next.get();
            next.set(id.wrapping_add(1));
            id
        });
        LISTENERS.with_borrow_mut(|listeners| {
            listeners.push(Listener {
                id,
                window: drag.0.stack,
                events,
            })
        });
        cleanup(move || {
            LISTENERS.with_borrow_mut(|listeners| listeners.retain(|listener| listener.id != id))
        });
        effect(move || {
            if !active.get() {
                target.clear();
            }
        });
        watch(async move {
            while let Some(event) = pending.next().await {
                match event {
                    DragEvent::Move(next) if active.get_untracked() => {
                        let route = drag.0.top();
                        let inside = contains(element, next.position).await;
                        #[cfg(test)]
                        route_tests::pause_after_measurement().await;
                        if drag.0.top() == route {
                            target.over.set(inside);
                            target.ghost.set(Some(next));
                        }
                    }
                    DragEvent::Drop(position, payload) => {
                        target.clear();
                        // As a move, a drop measured on one route never lands after another
                        // opens, even for the same thread (its panel).
                        let route = drag.0.top();
                        if active.get_untracked()
                            && let Some(keys) = parse_thread_drag_payload(&payload)
                        {
                            let inside = contains(element, position).await;
                            #[cfg(test)]
                            route_tests::pause_after_measurement().await;
                            if inside && active.get_untracked() && drag.0.top() == route {
                                on_drop(keys);
                            }
                        }
                    }
                    _ => target.clear(),
                }
                #[cfg(test)]
                route_tests::acknowledge_event();
            }
        });
        target
    }

    fn clear(self) {
        self.over.set(false);
        self.ghost.set(None);
    }

    pub(crate) fn highlight(self) -> impl IntoElement {
        when(
            move || self.over.get(),
            || {
                view().test_id("thread-context-drop-over")
                .app_class(tw("pointer-events-none absolute inset-0 z-20 rounded-2xl ring-2 ring-primary/60"))
                .accessible(false)
            },
        )
    }

    pub(crate) fn ghost(self) -> impl IntoElement {
        when(
            move || self.ghost.with(Option::is_some),
            move || {
                overlay().app_class(tw("pointer-events-none absolute inset-0 z-[100]"))
                .pointer_events(PointerEvents::None)
                .child(dynamic(move || {
                    let ghost = self.ghost.get()?;
                    Some(view()
                        .test_id("thread-context-drag-ghost")
                        .accessible(false)
                        .accessibility_elements_hidden(true)
                        .pointer_events(PointerEvents::None)
                        .app_class(tw("absolute flex max-w-72 flex-row items-center gap-2 rounded-lg border bg-popover px-3 py-2 text-sm shadow-lg"))
                        .top(px(ghost.position.y.0 + 12.0))
                        .left(px(ghost.position.x.0 + 12.0))
                        .child(icon_with_class(Icon::MessagesSquare, "size-4 shrink-0 text-secondary-label"))
                        .child(text(ghost.title).app_class(tw("truncate")).number_of_lines(1_u32))
                        .child((ghost.count > 1).then(|| {
                            text(format!("+{}", ghost.count - 1))
                                .app_class(tw("shrink-0 rounded-full bg-muted px-1.5 text-xs text-secondary-label"))
                        })))
                }))
            },
        )
    }
}

async fn contains(element: ElementRef, point: Point<Points>) -> bool {
    element.measure().await.is_some_and(|measurement| {
        let page = measurement.page;
        let size = measurement.frame.size;
        point.x >= page.x
            && point.x < page.x + size.width
            && point.y >= page.y
            && point.y < page.y + size.height
    })
}

pub(crate) struct ComposerThreadDrop {
    pub drafts: super::drafts::ComposerDrafts,
    pub editor: super::editor::ComposerEditor,
    pub attachments: Signal<Option<super::attachments::ComposerAttachments>>,
    pub disabled: Memo<bool>,
    pub imports: ThreadImportWork,
}

#[derive(Clone, Copy)]
pub(crate) struct ThreadImportWork(Signal<Vec<String>>);

impl ThreadImportWork {
    pub(crate) fn new() -> Self {
        Self(signal(Vec::new()))
    }

    fn begin(self, draft: String) -> PendingThreadImport {
        self.0.update(|pending| pending.push(draft.clone()));
        PendingThreadImport { work: self, draft }
    }

    pub(crate) fn blocks_submit(self, draft: &str) -> bool {
        self.0
            .with_untracked(|pending| pending.iter().any(|key| key == draft))
    }
}

struct PendingThreadImport {
    work: ThreadImportWork,
    draft: String,
}

impl Drop for PendingThreadImport {
    fn drop(&mut self) {
        if let Some(mut pending) = untracked(|| self.work.0.try_get()) {
            if let Some(index) = pending.iter().position(|key| key == &self.draft) {
                pending.remove(index);
            }
            self.work.0.try_set(pending);
        }
    }
}

pub(crate) fn composer_thread_drop_target<P: t3_client::platform::Platform + Clone + 'static>(
    element: ElementRef,
    client: t3_client::composition::ClientRuntime<P>,
    destination: ThreadKey,
    composer: ComposerThreadDrop,
) -> ThreadContextDropTarget {
    use t3_client::thread_views::composer::mobile_content::Insertion;

    let owner = crate::runtime::tasks::TaskOwner::here();
    let navigator = use_context::<Navigator>();
    let route = computed(move || navigator.map(|nav| nav.top()));
    let target_epoch = signal(0_u64);
    effect(move || {
        route.get();
        target_epoch.update(|epoch| *epoch = epoch.wrapping_add(1));
    });
    ThreadContextDropTarget::attach(element, destination.clone(), move |keys| {
        if composer.disabled.get_untracked() {
            return;
        }
        let client = client.clone();
        let destination = destination.clone();
        let editor = composer.editor.clone();
        let ComposerThreadDrop {
            drafts,
            attachments,
            disabled,
            ..
        } = composer;
        let service = client.composer_drafts();
        let initial_draft = service.editor_draft_key(&destination);
        let answer_epoch = service.editor_target_epoch(&destination);
        let epoch = target_epoch.get_untracked();
        let cross_environment = keys
            .iter()
            .any(|key| key.environment != destination.environment);
        let pending = cross_environment.then(|| composer.imports.begin(initial_draft.clone()));
        owner.spawn(async move {
            let _pending = pending;
            let active = || {
                !disabled.get_untracked()
                    && target_epoch.get_untracked() == epoch
                    && service.editor_target_epoch(&destination) == answer_epoch
                    && service.editor_draft_key(&destination) == initial_draft
                    && navigator.is_some_and(|navigator| match navigator.top() {
                        Route::Thread(key) | Route::ThreadPanel(key, _) => key == destination,
                        _ => false,
                    })
            };
            let linked = if cross_environment {
                client.thread_drop_links(&destination).await
            } else {
                Vec::new()
            };
            if !active() {
                return;
            }
            let snapshot = editor.read_snapshot();
            let insertion = Insertion {
                text: snapshot.value.clone(),
                start: snapshot.expanded_cursor,
                end: snapshot.expanded_cursor,
            };
            drafts.on_change(snapshot);
            match client.insert_dropped_threads(
                &destination,
                &initial_draft,
                &keys,
                &linked,
                &insertion,
            ) {
                Ok(true) => editor.focus(),
                Ok(false) => {}
                Err(t3_client::ClientError::Cancelled | t3_client::ClientError::SessionChanged) => {
                    return;
                }
                Err(_) => {
                    drop_notice(
                        "Unable to add thread",
                        "The composer is busy; try again once it is ready.",
                    );
                    return;
                }
            }
            for key in keys.into_iter().filter(|key| {
                key.environment != destination.environment && !linked.contains(&key.environment)
            }) {
                let Some(attachments) = attachments.get_untracked() else {
                    return;
                };
                let reservation = match attachments.reserve_thread_import() {
                    Ok(reservation) => reservation,
                    Err(t3_client::ClientError::InvalidPayload(message)) => {
                        client
                            .thread_actions()
                            .set_local_thread_error(destination.clone(), message);
                        return;
                    }
                    Err(_) => return,
                };
                let file = client.load_dropped_thread(&key, reservation.limit).await;
                if !active() {
                    return;
                }
                match file {
                    Ok(file) => attachments.add_thread_import(reservation, file).await,
                    Err(t3_client::ClientError::InvalidPayload(_)) => drop_notice(
                        "Unable to read the dropped thread",
                        "This thread exceeds the attachment size limit. Try a shorter thread.",
                    ),
                    Err(_) => drop_notice(
                        "Unable to read the dropped thread",
                        "Check that its environment is connected and up to date, then try again.",
                    ),
                }
            }
        });
    })
}

fn drop_notice(title: &'static str, description: &'static str) {
    use crate::ui::toast::{self, ToastOptions};
    toast::toast_manager().add(toast::stacked_thread_toast(ToastOptions {
        variant: toast::Variant::Error,
        title: title.into(),
        description: Some(description.into()),
        ..Default::default()
    }));
}

pub(crate) fn thread_import_notice() {
    use crate::ui::toast::{self, ToastOptions};
    toast::toast_manager().add(toast::stacked_thread_toast(ToastOptions {
        variant: toast::Variant::Info,
        title: "Still bringing attached context into this message.".into(),
        description: Some("Send again once its chip resolves.".into()),
        ..Default::default()
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::{Headless, WAIT};
    use t3_client::types::{EnvironmentId, ThreadId};

    fn thread(id: &str) -> ThreadKey {
        ThreadKey {
            environment: EnvironmentId("machine".into()),
            thread: ThreadId(id.into()),
        }
    }

    #[component]
    fn SyntheticThreadDrag() -> impl IntoElement {
        crate::theme::install(&crate::theme::ThemeChoice::default());
        let navigator = Navigator::new(Route::Thread(thread("destination")));
        provide_context(navigator);
        let drag = ThreadContextDrag::here().unwrap();
        let on_target = point(px(120.0), px(150.0));
        let off_target = point(px(420.0), px(150.0));
        let dropped = signal(Vec::<ThreadKey>::new());
        let source = thread_drag_payload(&[thread("source"), thread("other")]).unwrap();
        let form = element_ref();
        let surface = ThreadContextDropTarget::attach(form, thread("destination"), move |keys| {
            dropped.set(keys)
        });
        view()
            .app_class(tw("relative h-full w-full"))
            .child(
                view()
                    .app_class(tw("flex flex-row items-start gap-2"))
                    .child(control("Move", move || {
                        drag.move_to(on_target, "Dragged thread".into(), 2)
                    }))
                    .child(control("Switch away", move || navigator.open(Route::Home)))
                    .child(control("Switch back", move || {
                        navigator.open(Route::Thread(thread("destination")))
                    }))
                    .child(control("Drop outside", {
                        let source = source.clone();
                        move || drag.drop_at(off_target, source.clone())
                    }))
                    .child(control("Drop invalid", move || {
                        drag.drop_at(on_target, r#"["machine:"]"#.into())
                    }))
                    .child(control("Drop inside", move || {
                        drag.drop_at(on_target, source.clone())
                    })),
            )
            .child(
                view()
                    .element_ref(&form)
                    .test_id("thread-context-drop")
                    .app_class(tw("absolute left-8 top-16 h-48 w-64"))
                    .child(surface.highlight())
                    .child(surface.ghost())
                    .child(text(move || {
                        dropped.with(|keys| {
                            keys.iter()
                                .map(|key| key.thread.0.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        })
                    })),
            )
    }

    fn control(label: &'static str, press: impl Fn() + 'static) -> impl IntoElement {
        nsh_base::button()
            .accessibility_label(Some(SharedString::from(label)))
            .on_press(press)
            .child(text(SharedString::from(label)))
    }

    #[test]
    fn scoped_synthetic_drag_shows_ghost_and_drops_only_inside_the_mounted_target() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(680.0), px(400.0)),
            ..EngineConfig::new(Root::of::<SyntheticThreadDrag>())
        })
        .unwrap();
        let ghost = "id:thread-context-drag-ghost";
        app.wait_for("role:button[Move]").unwrap();
        for rejected in ["Drop outside", "Drop invalid"] {
            app.press("role:button[Move]").unwrap();
            app.wait_for(ghost).unwrap();
            app.wait_for("id:thread-context-drop-over").unwrap();
            assert!(app.screen().shows("Dragged thread"));
            assert!(app.screen().shows("+1"));
            app.press(&format!("role:button[{rejected}]")).unwrap();
            app.wait_for_gone(ghost, WAIT).unwrap();
            assert!(!app.screen().shows("source, other"));
        }
        app.press("role:button[Move]").unwrap();
        app.wait_for(ghost).unwrap();
        app.press("role:button[Drop inside]").unwrap();
        app.wait_for("source, other").unwrap();
        app.wait_for_gone(ghost, WAIT).unwrap();
    }

    #[test]
    fn a_move_on_another_route_leaves_the_composer_unhighlighted() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(680.0), px(400.0)),
            ..EngineConfig::new(Root::of::<SyntheticThreadDrag>())
        })
        .unwrap();
        app.wait_for("role:button[Switch away]").unwrap();
        app.press("role:button[Switch away]").unwrap();
        app.press("role:button[Move]").unwrap();
        app.settle();
        assert!(
            !app.screen()
                .matches("id:thread-context-drag-ghost")
                .unwrap()
        );
        assert!(!app.screen().matches("id:thread-context-drop-over").unwrap());
        app.press("role:button[Switch back]").unwrap();
        app.press("role:button[Move]").unwrap();
        app.wait_for("id:thread-context-drag-ghost").unwrap();
        app.wait_for("id:thread-context-drop-over").unwrap();
    }

    #[component]
    fn WindowDragScope() -> impl IntoElement {
        let origin = Navigator::new(Route::Thread(thread("destination")));
        let other = Navigator::new(Route::Thread(thread("destination")));
        let (outgoing, mut received) = mpsc::unbounded();
        let (unrelated, mut foreign) = mpsc::unbounded();
        LISTENERS.with_borrow_mut(|listeners| {
            listeners.push(Listener {
                id: u64::MAX,
                window: origin.stack,
                events: outgoing,
            });
            listeners.push(Listener {
                id: u64::MAX - 1,
                window: other.stack,
                events: unrelated,
            });
        });
        ThreadContextDrag(origin).move_to(point(px(2.0), px(3.0)), "Local drag".into(), 1);
        LISTENERS
            .with_borrow_mut(|listeners| listeners.retain(|listener| listener.id < u64::MAX - 1));
        let sender_received = matches!(received.try_recv(), Ok(DragEvent::Move(_)));
        let foreign_received = foreign.try_recv().is_ok();
        text(format!(
            "Origin received: {sender_received}, other received: {foreign_received}"
        ))
    }

    #[test]
    fn a_drag_event_reaches_only_listeners_in_its_window() {
        let mut app = Headless::start(EngineConfig::new(Root::of::<WindowDragScope>())).unwrap();
        app.wait_for("Origin received: true, other received: false")
            .unwrap();
    }

    #[component]
    fn CoveredTarget() -> impl IntoElement {
        crate::theme::install(&crate::theme::ThemeChoice::default());
        provide_context(Navigator::new(Route::Thread(thread("destination"))));
        let drag = ThreadContextDrag::here().unwrap();
        let dropped = signal(false);
        let source = thread_drag_payload(&[thread("source")]).unwrap();
        let form = element_ref();
        let surface = ThreadContextDropTarget::attach(form, thread("destination"), move |_| {
            dropped.set(true);
        });
        view()
            .app_class(tw("relative h-full w-full"))
            .child(control("Drop on covered target", move || {
                drag.drop_at(point(px(120.0), px(150.0)), source.clone());
            }))
            .child(
                view()
                    .element_ref(&form)
                    .app_class(tw("absolute left-8 top-16 h-48 w-64"))
                    .child(surface.highlight()),
            )
            .child(
                overlay()
                    .app_class(tw("absolute left-0 top-12 right-0 bottom-0"))
                    .child(
                        view()
                            .test_id("covering-dialog")
                            .app_class(tw("h-full w-full bg-background")),
                    ),
            )
            .child(when(dropped, || {
                text(String::from("Dropped through overlay"))
            }))
    }

    // TS drops only when the topmost element under the pointer is inside the target
    // (`threadContextDrag.ts:65-71`). The NSH pin has no read-only window hit-test, so a drop
    // still lands through this overlay today. Wiring the sidebar drag source is blocked on one.
    #[test]
    #[ignore = "needs NSH window hit-test"]
    fn a_covering_overlay_blocks_a_thread_drop() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(680.0), px(400.0)),
            ..EngineConfig::new(Root::of::<CoveredTarget>())
        })
        .unwrap();
        app.wait_for("id:covering-dialog").unwrap();
        app.press("role:button[Drop on covered target]").unwrap();
        assert!(
            app.wait_for_within("Dropped through overlay", WAIT)
                .is_err()
        );
    }

    const TRANSCRIPT_PATH: &str = "/api/orchestration/threads/source/transcript";

    #[derive(Clone, Copy, PartialEq)]
    enum DropCase {
        Local,
        Disabled,
        Loading,
        Full,
    }

    const DROP_CASES: [DropCase; 4] = [
        DropCase::Local,
        DropCase::Disabled,
        DropCase::Loading,
        DropCase::Full,
    ];

    /// Props must be JS values, so the case travels as its discriminant, its index here.
    #[derive(Clone, PartialEq, Props)]
    struct ComposerFixture {
        case: u16,
    }

    #[component]
    fn MountedThreadComposer(props: ComposerFixture) -> impl IntoElement {
        use crate::runtime::{Rt, host::Choice, tasks::TaskOwner};
        use serde_json::json;
        use std::rc::Rc;
        use t3_client::{
            ClientStore,
            composition::{ClientRuntime, Spawner},
            testing::environment::{self, FakeEnvironment, NOW},
            thread_views::{composer::target::ComposerTarget, link_request::serve_peer_links},
        };
        use t3_contracts::{
            chat_attachment::PROVIDER_SEND_TURN_MAX_ATTACHMENTS,
            orchestration_v2::OrchestrationV2CreationSource,
        };

        crate::theme::install(&crate::theme::ThemeChoice::default());
        let owner = TaskOwner::here();
        let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
        let server = FakeEnvironment::new("machine", spawn.clone());
        let remote =
            FakeEnvironment::at_origin("remote", "https://remote.example.test", spawn.clone());
        let case = DROP_CASES[usize::from(props.case)];
        serve_peer_links(&server);
        server.set_permissions(&["orchestration:read", "orchestration:operate", "access:read"]);
        server.edit_config(|config| {
            config["environment"]["capabilities"]["peerLinks"] = json!(true);
            config["environment"]["capabilities"]["fileAttachments"] =
                json!({"maxUploadBytes": 1024 * 1024});
            config["settings"]["linkedEnvironmentsEnabled"] = json!(true);
        });
        server.reply("peerLinks.list", Ok(json!({"links":[]})));
        server.set_shell(environment::shell(&[
            ("destination", "Destination"),
            ("source", "Child thread"),
        ]));
        let mut projection =
            environment::projection("destination", "Destination", json!([]), json!([]));
        if case == DropCase::Disabled {
            projection["runtimeRequests"] = json!([{
                "id":"request","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
                "kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},
                "createdAt":NOW,"resolvedAt":null
            }]);
            projection["turnItems"] = json!([{
                "type":"user_input_request","id":"input","threadId":"destination","runId":null,
                "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,
                "parentItemId":null,"ordinal":0,"status":"running","title":null,"startedAt":null,
                "completedAt":null,"updatedAt":NOW,"requestId":"request","questions":[{
                    "id":"answer","header":"Question","question":"Choose a scope","allowCustomAnswer":false,
                    "options":[{"label":"Source only","description":"Use the source","value":"source"}]
                }]
            }]);
        }
        server.set_thread("destination", projection);
        let requested = stored(Some(remote.defer_http("GET", TRANSCRIPT_PATH)));
        let key = thread("destination");
        let store = ClientStore::default();
        let client = ClientRuntime::new(
            server.platform().with_environment(&remote),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Demo));
        provide_context(Navigator::new(Route::Thread(key.clone())));
        let ready = signal(false);
        let reservations = stored(Vec::new());
        let starting = client.clone();
        let opening = key.clone();
        let local_pairing = server.pairing();
        let remote_pairing = remote.pairing();
        owner.spawn(async move {
            starting.pair(local_pairing).await.unwrap();
            if case != DropCase::Local {
                starting.pair(remote_pairing).await.unwrap();
            }
            starting.composer_drafts().load().await.unwrap();
            starting.open_thread(&opening);
            if case == DropCase::Full {
                let attachments = starting
                    .composer_attachments(&ComposerTarget::Thread(opening))
                    .unwrap();
                reservations.with(|held| {
                    held.extend(
                        (0..PROVIDER_SEND_TURN_MAX_ATTACHMENTS)
                            .map(|_| attachments.reserve_thread_import().unwrap()),
                    );
                });
            }
            ready.set(true);
        });
        let drag = ThreadContextDrag::here().unwrap();
        let composer = element_ref();
        let drafts = client.composer_drafts();
        let draft_key = key.clone();
        let mut changes = drafts.changes();
        let has_context = signal(false);
        watch(async move {
            while changes.next().await.is_some() {
                let id = drafts.thread_draft_key(&draft_key);
                let doc = drafts.document();
                let value = &doc.borrow()["draftsByThreadKey"][id];
                let stored = &value["threadContexts"][0];
                has_context.set(
                    stored["threadId"] == "source"
                        && stored["label"] == "Child thread"
                        && value["prompt"]
                            .as_str()
                            .is_some_and(|prompt| prompt.contains("[Child thread]")),
                );
            }
        });
        let traffic = signal(String::new());
        let errors = client.thread_actions();
        let errored = key.clone();
        let contents = view()
            .app_class(tw("flex h-full w-full flex-col"))
            .child(when(ready, move || {
                control("Drop child thread", move || {
                    owner.spawn(async move {
                        let bounds = composer.measure().await.unwrap();
                        let point = point(bounds.page.x + px(140.0), bounds.page.y + px(25.0));
                        let mut source = thread("source");
                        if case != DropCase::Local {
                            source.environment = EnvironmentId("remote".into());
                        }
                        drag.move_to(point, "Child thread".into(), 1);
                        drag.drop_at(point, thread_drag_payload(&[source]).unwrap());
                    });
                })
            }))
            .child((case != DropCase::Local).then(|| {
                view()
                    .child(control("Read drop traffic", move || {
                        traffic.set(format!(
                            "Peer reads: {}, sends: {}, error: {}",
                            server.calls("peerLinks.list").len(),
                            server.calls("orchestration.dispatchCommand").len(),
                            errors
                                .local_thread_error(&errored)
                                .unwrap_or_else(|| "none".into())
                        ));
                    }))
                    .child(control("Finish transcript request", move || {
                        requested
                            .with(Option::take)
                            .unwrap()
                            .send(Ok((404, json!({}))))
                            .unwrap();
                    }))
                    .child(text(move || traffic.get()))
            }))
            .child(view().element_ref(&composer).child(
                crate::screens::thread::composer::thread_composer(client, key),
            ))
            .child(when(has_context, || {
                text(String::from("Child reference in draft"))
            }));
        crate::ui::toast::toast_provider(contents, crate::ui::toast::Position::TopRight)
    }

    fn mount_thread_composer(case: DropCase) -> Headless {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(900.0), px(600.0)),
            ..EngineConfig::new(Root::new::<MountedThreadComposer>(move || {
                ComposerFixture { case: case as u16 }
            }))
        })
        .unwrap();
        app.wait_for("role:button[Drop child thread]").unwrap();
        app.wait_for("id:thread-context-drop").unwrap();
        app
    }

    /// The fake servers' counters are not reactive, so read them again until they match.
    fn wait_for_traffic(app: &mut Headless, expected: &str) {
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            app.press("role:button[Read drop traffic]").unwrap();
            if app
                .wait_for_within(expected, std::time::Duration::from_millis(100))
                .is_ok()
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "drop traffic never read {expected:?}"
            );
        }
    }

    #[test]
    fn the_thread_composer_turns_a_scoped_drop_into_draft_context() {
        let mut app = mount_thread_composer(DropCase::Local);
        app.press("role:button[Drop child thread]").unwrap();
        app.wait_for("Child reference in draft").unwrap();
    }

    #[test]
    fn a_disabled_composer_does_not_start_resolving_a_thread_drop() {
        let mut app = mount_thread_composer(DropCase::Disabled);
        app.wait_for("Choose a scope").unwrap();
        app.press("role:button[Drop child thread]").unwrap();
        app.settle();
        wait_for_traffic(&mut app, "Peer reads: 0, sends: 0, error: none");
    }

    #[test]
    fn a_transcript_in_flight_blocks_the_mounted_submit_action() {
        let mut app = mount_thread_composer(DropCase::Loading);
        app.type_text("id:composer-editor", "Use the thread context")
            .unwrap();
        app.press("role:button[Drop child thread]").unwrap();
        app.settle();
        wait_for_traffic(&mut app, "Peer reads: 1, sends: 0, error: none");
        app.press("role:button[Submit message]").unwrap();
        app.wait_for("Still bringing attached context into this message.")
            .unwrap();
        wait_for_traffic(&mut app, "Peer reads: 1, sends: 0, error: none");
        app.press("role:button[Finish transcript request]").unwrap();
        app.wait_for("Unable to read the dropped thread").unwrap();
        app.press("role:button[Submit message]").unwrap();
        wait_for_traffic(&mut app, "Peer reads: 1, sends: 1, error: none");
    }

    #[test]
    fn a_full_composer_explains_why_it_cannot_import_a_thread() {
        let mut app = mount_thread_composer(DropCase::Full);
        app.press("role:button[Drop child thread]").unwrap();
        app.settle();
        wait_for_traffic(
            &mut app,
            "Peer reads: 1, sends: 0, error: You can attach up to 100 files per message.",
        );
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use crate::state::nav::ThreadPanel;
    use futures::channel::oneshot;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::{Headless, WAIT};
    use t3_client::types::{EnvironmentId, ThreadId};

    thread_local! {
        static HOLD: RefCell<Option<(Signal<u16>, oneshot::Receiver<()>)>> = const { RefCell::new(None) };
        static FINISH: std::cell::Cell<Option<Signal<u16>>> = const { std::cell::Cell::new(None) };
    }

    pub(super) async fn pause_after_measurement() {
        let Some((stage, receiver)) = HOLD.with_borrow_mut(Option::take) else {
            return;
        };
        stage.set(1);
        receiver.await.unwrap();
        FINISH.set(Some(stage));
    }

    pub(super) fn acknowledge_event() {
        if let Some(stage) = FINISH.take() {
            stage.set(2);
        }
    }

    fn destination() -> ThreadKey {
        ThreadKey {
            environment: EnvironmentId("machine".into()),
            thread: ThreadId("destination".into()),
        }
    }

    fn control(label: &'static str, action: impl Fn() + 'static) -> impl IntoElement {
        nsh_base::button()
            .accessibility_label(Some(SharedString::from(label)))
            .on_press(action)
            .child(text(SharedString::from(label)))
    }

    /// A drag target on one thread whose measurement is held until "Release measurement", so a
    /// route can change between the measurement and its result.
    #[component]
    fn RouteProbe() -> impl IntoElement {
        crate::theme::install(&crate::theme::ThemeChoice::default());
        let nav = Navigator::new(Route::Thread(destination()));
        provide_context(nav);
        let drag = ThreadContextDrag::here().unwrap();
        let form = element_ref();
        let drops = signal(0_u16);
        let target = ThreadContextDropTarget::attach(form, destination(), move |_| {
            drops.update(|count| *count += 1);
        });
        let stage = signal(0_u16);
        let release = stored(None::<oneshot::Sender<()>>);
        let run = move |is_drop| {
            let (tx, rx) = oneshot::channel();
            release.with(|slot| *slot = Some(tx));
            HOLD.with_borrow_mut(|slot| *slot = Some((stage, rx)));
            let position = point(px(120.0), px(150.0));
            if is_drop {
                drag.drop_at(position, thread_drag_payload(&[destination()]).unwrap());
            } else {
                drag.move_to(position, "Measured move".into(), 1);
            }
        };
        view()
            .app_class(tw("relative h-full w-full"))
            .child(
                view()
                    .app_class(tw("flex flex-row items-start gap-4"))
                    .child(control("Hold move", move || run(false)))
                    .child(control("Hold drop", move || run(true)))
                    .child(control("Go home", move || nav.open(Route::Home)))
                    .child(control("Open panel", move || {
                        nav.open(Route::ThreadPanel(destination(), ThreadPanel::Files));
                    }))
                    .child(control("Release measurement", move || {
                        release.with(Option::take).unwrap().send(()).unwrap();
                    }))
                    .child(text(move || format!("Stage {}", stage.get())))
                    .child(text(move || format!("Drops {}", drops.get()))),
            )
            .child(
                view()
                    .element_ref(&form)
                    .app_class(tw("absolute left-8 top-16 h-48 w-64"))
                    .child(target.highlight()),
            )
            .child(target.ghost())
    }

    fn run_route(action: &str, before: Option<&str>, during: Option<&str>) -> (bool, bool, bool) {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(900.0), px(400.0)),
            ..EngineConfig::new(Root::of::<RouteProbe>())
        })
        .unwrap();
        app.wait_for_within("Stage 0", WAIT).unwrap();
        if let Some(before) = before {
            app.press(&format!("role:button[{before}]")).unwrap();
        }
        app.press(&format!("role:button[{action}]")).unwrap();
        app.wait_for_within("Stage 1", WAIT).unwrap();
        if let Some(during) = during {
            app.press(&format!("role:button[{during}]")).unwrap();
        }
        app.press("role:button[Release measurement]").unwrap();
        app.wait_for_within("Stage 2", WAIT).unwrap();
        app.settle();
        let screen = app.screen();
        let drop = screen.matches("Drops 1").unwrap();
        let ghost = screen.matches("id:thread-context-drag-ghost").unwrap();
        let hover = screen.matches("id:thread-context-drop-over").unwrap();
        (drop, ghost, hover)
    }

    #[test]
    fn an_unchanged_route_accepts_moves_and_drops() {
        for route in [None, Some("Open panel")] {
            assert_eq!(run_route("Hold move", route, None), (false, true, true));
            assert_eq!(run_route("Hold drop", route, None), (true, false, false));
        }
    }

    #[test]
    fn leaving_the_active_thread_during_measurement_refuses_moves_and_drops() {
        assert_eq!(
            run_route("Hold move", None, Some("Go home")),
            (false, false, false)
        );
        assert_eq!(
            run_route("Hold drop", None, Some("Go home")),
            (false, false, false)
        );
    }

    #[test]
    fn opening_a_panel_during_measurement_refuses_the_stale_move() {
        assert_eq!(
            run_route("Hold move", None, Some("Open panel")),
            (false, false, false)
        );
    }

    #[test]
    fn opening_a_panel_during_measurement_refuses_the_stale_drop() {
        assert_eq!(
            run_route("Hold drop", None, Some("Open panel")),
            (false, false, false)
        );
    }
}
