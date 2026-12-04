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
                        let inside = contains(element, next.position).await;
                        if active.get_untracked() {
                            target.over.set(inside);
                            target.ghost.set(Some(next));
                        }
                    }
                    DragEvent::Drop(position, payload) => {
                        target.clear();
                        if active.get_untracked()
                            && let Some(keys) = parse_thread_drag_payload(&payload)
                            && contains(element, position).await
                            && active.get_untracked()
                        {
                            on_drop(keys);
                        }
                    }
                    _ => target.clear(),
                }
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
                let Some(reservation) = attachments.reserve_thread_import() else {
                    return;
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
        provide_context(Navigator::new(Route::Thread(thread("destination"))));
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

    #[component]
    fn MountedThreadComposer() -> impl IntoElement {
        use crate::runtime::{Rt, host::Choice, tasks::TaskOwner};
        use std::rc::Rc;
        use t3_client::{
            ClientStore,
            composition::{ClientRuntime, Spawner},
            testing::environment::{self, FakeEnvironment},
        };
        use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

        crate::theme::install(&crate::theme::ThemeChoice::default());
        let owner = TaskOwner::here();
        let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
        let server = FakeEnvironment::new("machine", spawn.clone());
        server.set_shell(environment::shell(&[
            ("destination", "Destination"),
            ("source", "Child thread"),
        ]));
        server.set_thread(
            "destination",
            environment::projection(
                "destination",
                "Destination",
                serde_json::json!([]),
                serde_json::json!([]),
            ),
        );
        let key = thread("destination");
        let store = ClientStore::default();
        let client = ClientRuntime::new(
            server.platform(),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Demo));
        provide_context(Navigator::new(Route::Thread(key.clone())));
        let ready = signal(false);
        let starting = client.clone();
        let opening = key.clone();
        owner.spawn(async move {
            starting.pair(server.pairing()).await.unwrap();
            starting.composer_drafts().load().await.unwrap();
            starting.open_thread(&opening);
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
        view()
            .app_class(tw("flex h-full w-full flex-col"))
            .child(when(
                move || ready.get(),
                move || {
                    control("Drop child thread", move || {
                        owner.spawn(async move {
                            let bounds = composer.measure().await.unwrap();
                            let point = point(bounds.page.x + px(140.0), bounds.page.y + px(25.0));
                            drag.move_to(point, "Child thread".into(), 1);
                            drag.drop_at(point, thread_drag_payload(&[thread("source")]).unwrap());
                        });
                    })
                },
            ))
            .child(view().element_ref(&composer).child(
                crate::screens::thread::composer::thread_composer(client, key),
            ))
            .child(when(
                move || has_context.get(),
                || text(String::from("Child reference in draft")),
            ))
    }

    #[test]
    fn the_thread_composer_turns_a_scoped_drop_into_draft_context() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            viewport: size(px(900.0), px(600.0)),
            ..EngineConfig::new(Root::of::<MountedThreadComposer>())
        })
        .unwrap();
        app.wait_for("role:button[Drop child thread]").unwrap();
        app.wait_for("id:thread-context-drop").unwrap();
        app.press("role:button[Drop child thread]").unwrap();
        app.wait_for("Child reference in draft").unwrap();
    }
}
