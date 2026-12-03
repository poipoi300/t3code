//! ChatTerminalDrawers. The shell owns the keyed terminal views. Each workspace reserves
//! its drawer's space beside the right panel and supplies the anchor for the active view.
use futures::{StreamExt, stream};
use nsh_core::{NodeId, overlay::OverlayAnchor, prelude::*};
use t3_client::{services::terminal_sessions::mounted_drawer_threads, types::ThreadKey};

use super::drawer::{DrawerVisibility, FocusSignal, thread_terminal_drawer};
use crate::{
    runtime::{rt, services::terminal::TerminalServices, tasks::watch},
    screens::panel::PanelHost,
    state::nav::{Navigator, Route},
    theme::tw,
};

#[derive(Clone, PartialEq)]
struct DockAnchor {
    thread: ThreadKey,
    pub node: NodeId,
    pub width: Points,
}

#[derive(Clone, Copy)]
pub(crate) struct TerminalDock {
    pub(super) active: Memo<Option<ThreadKey>>,
    pub(super) focus: FocusSignal,
    pub(super) height: Signal<Option<(ThreadKey, f32)>>,
    anchor: Signal<Option<DockAnchor>>,
    mounted: Signal<Vec<ThreadKey>>,
}

impl TerminalDock {
    pub(crate) fn new(services: TerminalServices, nav: Navigator) -> Self {
        let active = computed(move || match nav.top() {
            Route::Thread(key) => Some(key),
            _ => None,
        });
        let store = rt().store.store();
        let changes = signal(0_u64);
        let mut notices = stream::select(services.0.ui_changes(), store.subscribe().map(|_| ()));
        {
            let services = services.clone();
            watch(async move {
                let _ = services.0.load().await;
                changes.update(|revision| *revision += 1);
                while notices.next().await.is_some() {
                    changes.update(|revision| *revision += 1);
                }
            });
        }
        let mounted = signal(Vec::new());
        let previous = stored(None::<ThreadKey>);
        effect(move || {
            let active = active.get();
            if let Some(old) = previous.replace(active.clone())
                && active.as_ref() != Some(&old)
            {
                services.0.clear_script_launch(&old);
            }

            changes.get();
            let current = mounted.get_untracked();
            let snapshot = store.snapshot();
            let next = mounted_drawer_threads(&snapshot, &current, active.as_ref(), |thread| {
                services.0.is_open(thread)
            });
            mounted.set(next);
        });
        Self {
            active,
            focus: signal(None),
            height: signal(None),
            anchor: signal(None),
            mounted,
        }
    }

    pub(crate) fn slot(self, key: ThreadKey) -> impl IntoElement {
        let current = stored(key);
        let active = computed(move || {
            self.active
                .with(|active| active.as_ref() == Some(&current.get()))
        });
        let anchor = element_ref();
        view().app_class(tw("shrink-0")).child(when(
            move || active.get(),
            move || {
                view()
                    .h(move || {
                        px(self.height.with(|height| {
                            height
                                .as_ref()
                                .filter(|(key, _)| *key == current.get())
                                .map_or(0.0, |(_, height)| *height)
                        }))
                    })
                    .app_class(tw("flex shrink-0 flex-col"))
                    .child(view().flex_1())
                    .child(
                        view()
                            .element_ref(&anchor)
                            .test_id("thread-terminal-dock-anchor")
                            .h(px(0.0))
                            .on_layout(move |bounds: &Bounds<Points>| {
                                if active.get_untracked()
                                    && bounds.size.width.0 > 0.0
                                    && let Some(node) = anchor.node()
                                {
                                    self.anchor.set(Some(DockAnchor {
                                        thread: current.get(),
                                        node,
                                        width: bounds.size.width,
                                    }));
                                }
                            }),
                    )
            },
        ))
    }

    pub(crate) fn drawers(self, services: TerminalServices, host: PanelHost) -> impl IntoElement {
        let anchor = computed(move || {
            self.anchor.with(|anchor| {
                anchor
                    .as_ref()
                    .filter(|anchor| {
                        self.active
                            .with(|active| active.as_ref() == Some(&anchor.thread))
                    })
                    .cloned()
            })
        });
        overlay()
            .placement(Placement::Top)
            .align(Align::Start)
            .offset(px(0.0))
            .margin(px(0.0))
            .anchor_to(move || {
                anchor.with(|anchor| {
                    anchor.as_ref().map_or(OverlayAnchor::None, |anchor| {
                        OverlayAnchor::Node(anchor.node)
                    })
                })
            })
            .child(
                view()
                    .w(move || {
                        anchor.with(|anchor| anchor.as_ref().map_or(px(0.0), |anchor| anchor.width))
                    })
                    .child(each(
                        move || {
                            let mut mounted = self.mounted.get();
                            // The active thread also owns the drawer keyboard commands while closed.
                            if let Some(active) = self.active.get()
                                && !mounted.contains(&active)
                            {
                                mounted.push(active);
                            }
                            mounted
                        },
                        |key| (key.environment.0.clone(), key.thread.0.clone()),
                        move |key, _| {
                            let key = key.get_untracked();
                            let target = stored(key.clone());
                            let active = computed(move || {
                                self.active
                                    .with(|active| active.as_ref() == Some(&target.get()))
                            });
                            let panel = host.panel(key.clone());
                            let visible = computed(move || {
                                active.get()
                                    && anchor.with(Option::is_some)
                                    && !panel.with(|panel| {
                                        panel.is_open && panel.maximized == Some(true)
                                    })
                            });
                            // Keep the grid laid out at its last width while hidden. A
                            // display:none ancestor makes NSH resize the terminal to 1×1.
                            let last_width = signal(px(0.0));
                            effect(move || {
                                if active.get()
                                    && let Some(anchor) = anchor.get()
                                {
                                    last_width.set(anchor.width);
                                }
                            });
                            let retained = computed(move || {
                                last_width.get().0 > 0.0
                                    && self.mounted.with(|mounted| mounted.contains(&target.get()))
                            });
                            view()
                                .flex_col()
                                .w(move || last_width.get())
                                .app_class(move || {
                                    tw(if visible.get() {
                                        "relative"
                                    } else {
                                        "absolute left-0 top-0 invisible"
                                    })
                                })
                                .child(thread_terminal_drawer(
                                    services.clone(),
                                    key,
                                    DrawerVisibility {
                                        focus: self.focus,
                                        active,
                                        visible,
                                        retained: Some(retained),
                                        dock_height: Some(self.height),
                                    },
                                ))
                        },
                    )),
            )
    }
}
