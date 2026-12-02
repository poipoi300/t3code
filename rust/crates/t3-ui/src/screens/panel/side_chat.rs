//! Side-chat tabs belong to the parent workspace. Only the child's timeline receives its stream.
use super::{
    Action, PanelHost, PanelRegistration, Surface, SurfaceContent, SurfaceContext, SurfaceKind,
};
use crate::{
    i18n::{Text, Value, t, tr},
    runtime::{rt, tasks::TaskOwner},
    state::nav::{Navigator, Route},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        input::{InputSize, text_field},
        toast::{ToastId, ToastOptions, Variant, toast_manager},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};
use futures::future::LocalBoxFuture;
use nsh_core::prelude::*;
use std::{cell::RefCell, future::Future, rc::Rc};
use t3_client::{
    ClientError,
    composition::{
        ClientRuntime,
        lineage::{BoundThread, RelatedThread, Relation},
    },
    platform::Platform,
    types::{ThreadId, ThreadKey},
};
use t3_contracts::orchestration_v2::OrchestrationV2ThreadTitles;

type Render = dyn Fn(ThreadKey, Prop<bool>, Prop<bool>, Prop<bool>, Signal<bool>) -> AnyElement;
#[derive(Clone)]
pub(super) struct DetailsRelationships(pub Rc<Render>);
type ReadTabTitle = dyn Fn(ThreadKey, ThreadId) -> Memo<Option<String>>;
#[derive(Clone)]
pub(super) struct SideChatTabTitle(pub Rc<ReadTabTitle>);
type Release = dyn Fn(&ThreadKey, &ThreadId);
#[derive(Clone)]
pub(super) struct ReleaseUnused(pub Rc<Release>);
#[derive(Clone, Copy)]
struct CommandOwner(TaskOwner);

fn notice(title: &'static str, variant: Variant, description: Option<String>) -> ToastId {
    toast_manager().add(ToastOptions {
        title: Text::from(title),
        variant,
        description: description.map(Text::content),
        ..Default::default()
    })
}

fn error_message(error: &ClientError) -> String {
    match error {
        ClientError::Unsupported(reason) => t(reason),
        _ => error.to_string(),
    }
}

fn open(host: PanelHost, parent: &ThreadKey, child: ThreadId) {
    host.apply(
        parent,
        Action::OpenSurface(Surface {
            id: format!("side-chat:{}", child.0),
            content: SurfaceContent::SideChat { thread_id: child },
        }),
    );
}

fn selected(key: &ThreadKey, nav: Option<Navigator>) -> bool {
    nav.is_none_or(|nav| nav.top().thread() == Some(key))
}

fn binding<P: Platform + Clone + 'static>(
    client: Stored<ClientRuntime<P>>,
    key: ThreadKey,
    active: Prop<bool>,
) -> Memo<Option<BoundThread>> {
    let nav = use_context::<Navigator>();
    let runtime = rt();
    let session = runtime.store.shell_state(key.environment.clone(), |state| {
        state.map(|s| (s.session, s.status))
    });
    computed(move || {
        let live = session
            .get()
            .is_some_and(|(_, status)| status == t3_client::types::SyncStatus::Live);
        runtime.environments_signal().with(|_| ());
        (live && active.get() && selected(&key, nav))
            .then(|| client.with(|c| BoundThread::capture(c, key.clone())))
            .flatten()
    })
}

fn control(
    label: String,
    glyph: Icon,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    nsh_base::button().accessibility_label(SharedString::from(label.clone())).disabled(disabled).on_press(press)
        .app_class(tw("flex min-w-0 flex-row items-center gap-2 rounded-md px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(icon_with_class(glyph,"size-4 shrink-0 text-muted-foreground"))
        .child(text(SharedString::from(label)).app_class(tw("min-w-0 truncate text-sm")))
}

#[derive(Clone, Copy)]
struct Actions {
    origin: Stored<BoundThread>,
    active: Prop<bool>,
    nav: Option<Navigator>,
    tasks: TaskOwner,
    busy: Signal<bool>,
    last: Signal<Option<ToastId>>,
}

impl Actions {
    fn new(origin: BoundThread, active: Prop<bool>) -> Self {
        let last = signal(None);
        Self {
            origin: stored(origin),
            active,
            nav: use_context::<Navigator>(),
            tasks: use_context::<CommandOwner>().map_or_else(TaskOwner::here, |o| o.0),
            busy: signal(false),
            last,
        }
    }
    fn selected(self) -> Option<ThreadKey> {
        let key = self.origin.try_with(|o| o.key.clone())?;
        (self.active.get() && selected(&key, self.nav)).then_some(key)
    }
    fn current<P: Platform + Clone + 'static>(self, c: &ClientRuntime<P>) -> bool {
        let selected = self.selected();
        self.origin
            .try_with(|o| o.current(c, selected.as_ref()))
            .unwrap_or(false)
    }
    fn run<P, F>(
        self,
        c: Stored<ClientRuntime<P>>,
        title: &'static str,
        work: impl FnOnce(ClientRuntime<P>, BoundThread) -> F + 'static,
    ) where
        P: Platform + Clone + 'static,
        F: Future<Output = Result<(), ClientError>> + 'static,
    {
        if self.busy.get_untracked() {
            return;
        }
        if let Some(old) = self.last.get_untracked() {
            toast_manager().close(old);
        }
        let origin = self.origin.get();
        let key = origin.key.clone();
        self.busy.set(true);
        self.tasks.spawn(async move {
            let client = c.get();
            let result = if self.current(&client) {
                work(client, origin).await
            } else {
                Err(ClientError::SessionChanged)
            };
            self.busy.try_set(false);
            if let Err(error) = result
                && (self.selected().is_some()
                    || matches!(
                        error,
                        ClientError::DeliveryUnknown | ClientError::SessionChanged
                    ) && selected(&key, self.nav))
            {
                self.last.try_set(Some(notice(
                    title,
                    Variant::Error,
                    Some(error_message(&error)),
                )));
            }
        });
    }
}

pub fn registration<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    host: PanelHost,
) -> PanelRegistration {
    let c = stored(client.clone());
    provide_context(DetailsRelationships(Rc::new(
        move |key, active, lineage, side, present| {
            let bound = binding(c, key, active);
            dynamic(move || {
                let Some(origin) = bound.get() else {
                    present.set(false);
                    return None;
                };
                Some(untracked(|| {
                    relationship_list(c, origin, host, active, lineage, side, present)
                }))
            })
            .into_element()
        },
    )));
    let nav = use_context::<Navigator>();
    let owner = TaskOwner::here();
    provide_context(CommandOwner(owner));
    let release = ReleaseUnused(Rc::new(move |parent, child| {
        let client = c.get();
        let Some(bound) = BoundThread::capture(&client, parent.clone()) else {
            return;
        };
        if !bound.can_operate(&client) || bound.side_chat(&client, child).is_none() {
            return;
        }
        let (key, child) = (parent.clone(), child.clone());
        owner.spawn(async move {
            let result = bound
                .delete_side_chat(&client, selected(&key, nav).then_some(&key), &child, true)
                .await;
            if let Err(error) = result
                && selected(&key, nav)
            {
                notice(
                    "Could not delete the side chat",
                    Variant::Error,
                    Some(error_message(&error)),
                );
            }
        });
    }));
    provide_context(release);
    let pending = Rc::new(RefCell::new(Vec::new()));
    let starter = SideChatStarter(Rc::new(move |key, prompt| {
        let client = c.get();
        let bound = BoundThread::capture(&client, key.clone());
        let pending = pending.clone();
        Box::pin(async move {
            let parent = bound.ok_or(ClientError::SessionChanged)?;
            if pending.borrow().contains(&parent) {
                return Err(ClientError::Unsupported("A side chat is already starting."));
            }
            pending.borrow_mut().push(parent.clone());
            let _starting = StartingSideChat {
                pending,
                target: parent.clone(),
            };
            let current = || selected(&key, nav).then(|| key.clone());
            let child = parent.start_side_chat(&client, current, &prompt).await?;
            if !parent.current(&client, current().as_ref()) {
                return Err(ClientError::SessionChanged);
            }
            open(host, &key, child);
            Ok(())
        })
    }));
    provide_context(starter.clone());
    let runtime = rt();
    let unavailable = computed(move || {
        let route = nav.map(|nav| nav.top())?;
        let Some(key) = route.thread().cloned() else {
            return matches!(route, Route::Draft(_) | Route::NewThread)
                .then(|| computed(|| Some("Side chats start after the first message.")));
        };
        let client = c.get();
        let projection = runtime.store.thread_state(key.clone(), |s| {
            s.map(|s| (s.session, s.status, s.generation))
        });
        let shell = runtime.store.shell_state(key.environment.clone(), |s| {
            s.map(|s| (s.session, s.status, s.generation))
        });
        Some(computed(move || {
            runtime.store.track_environments();
            shell.get();
            projection.get();
            BoundThread::capture(&client, key.clone()).map_or(
                Some("Side chats are not ready yet. Try again in a moment."),
                |b| b.fork_unavailable(&client),
            )
        }))
    });
    provide_context(SideChatTabTitle(Rc::new(move |parent, child| {
        let origin = binding(c, parent.clone(), true.into());
        let shell = runtime.store.shell(parent.environment);
        computed(move || {
            shell.with(|_| ());
            let client = c.get();
            origin.get()?.side_chat(&client, &child)?.title(&client)
        })
    })));
    PanelRegistration::new(
        SurfaceKind::SideChat,
        Prop::bind(move || {
            unavailable
                .get()
                .and_then(|reason| reason.get())
                .map(Text::from)
        }),
        move |key| {
            let future = (starter.0)(key.clone(), String::new());
            owner.spawn(async move {
                if let Err(error) = future.await
                    && selected(&key, nav)
                {
                    notice(
                        "Could not start a side chat.",
                        Variant::Error,
                        Some(error_message(&error)),
                    );
                }
            });
        },
        move |context| pane(c, context),
    )
}

struct StartingSideChat {
    pending: Rc<RefCell<Vec<BoundThread>>>,
    target: BoundThread,
}
impl Drop for StartingSideChat {
    fn drop(&mut self) {
        self.pending
            .borrow_mut()
            .retain(|target| target != &self.target);
    }
}

type StartSideChat = dyn Fn(ThreadKey, String) -> LocalBoxFuture<'static, Result<(), ClientError>>;
#[derive(Clone)]
pub(crate) struct SideChatStarter(Rc<StartSideChat>);

impl SideChatStarter {
    /// A submitted slash command is consumed when delivery is uncertain. Restoring the
    /// parent draft would offer the same message for a second fork.
    pub(crate) fn submit_prompt(
        &self,
        key: ThreadKey,
        prompt: String,
    ) -> LocalBoxFuture<'static, Result<(), t3_client::composition::SendError>> {
        let nav = use_context::<Navigator>();
        let start = (self.0)(key.clone(), prompt);
        Box::pin(async move {
            match start.await {
                Err(error @ ClientError::DeliveryUnknown) => {
                    if selected(&key, nav) {
                        notice(
                            "Could not start a side chat.",
                            Variant::Error,
                            Some(error_message(&error)),
                        );
                    }
                    Ok(())
                }
                result => result.map_err(|error| {
                    t3_client::composition::SendError::Rejected(error_message(&error))
                }),
            }
        })
    }
}

mod pane;
mod relationships;
use pane::pane;
use relationships::relationship_list;

#[cfg(test)]
#[path = "side_chat_tests.rs"]
mod tests;
