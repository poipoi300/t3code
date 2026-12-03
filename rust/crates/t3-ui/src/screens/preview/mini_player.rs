//! The floating browser preview over a thread's chat (`ThreadPreviewMiniPlayer.tsx`).
//!
//! A server tab the agent reveals floats here when Settings → Browser → Auto-show floating
//! preview is on (or the agent forces it) and the tab has no panel tab yet. The layout and the
//! store are `t3_client::preview::mini_player`; this is the shell around the stream.
use std::rc::Rc;

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    preview::{
        browser::BrowserAccess,
        mini_player::{
            CORNER_RADIUS, Direction, Frame, MiniPlayers, Obstacles, Position, Reveal, Size,
            clamp_position, freshly_revealed, resize, resolve_frame, reveal_action,
        },
    },
    types::ThreadKey,
    view_logic::shell::preview_state::ThreadPreview,
};
use t3_contracts::{base_schemas::TrimmedNonEmptyString, preview::PreviewSessionSnapshot};

use crate::{
    i18n::t,
    runtime::tasks::watch,
    screens::panel::{Action, PanelHost, SurfaceContent},
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

use super::find::FindBar;
use super::stream::{StreamControls, server_browser_surface};

/// What the floating browser sizes itself from before the stream reports the page: the fill
/// viewport's seed (`RESPONSIVE_SEED_SIZE`).
const SOURCE: Size = Size {
    width: 1_280.0,
    height: 800.0,
};

type Overlay = dyn Fn(ThreadKey, Signal<(f32, f32)>, Memo<Obstacles>) -> AnyElement;

/// Provided with the client services; the thread workspace mounts [`MiniPlayerHost::overlay`]
/// over its chat canvas.
#[derive(Clone)]
pub struct MiniPlayerHost {
    players: Signal<MiniPlayers<ThreadKey>>,
    overlay: Rc<Overlay>,
}

impl MiniPlayerHost {
    pub fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>, host: PanelHost) -> Self {
        let players = signal_with(MiniPlayers::default(), SignalEquals::Never);
        let client = client.clone();
        let overlay: Rc<Overlay> = Rc::new(move |key, canvas, obstacles| {
            overlay(client.clone(), host, players, key, canvas, obstacles).into_element()
        });
        Self { players, overlay }
    }

    /// `obstacles` are the chat's composer and its inline details card, which the player keeps
    /// clear of.
    pub fn overlay(
        &self,
        key: ThreadKey,
        canvas: Signal<(f32, f32)>,
        obstacles: Memo<Obstacles>,
    ) -> AnyElement {
        (self.overlay)(key, canvas, obstacles)
    }

    /// The floating browser of `key`'s chat, if one is open.
    pub fn player(&self, key: &ThreadKey) -> Option<t3_client::preview::mini_player::MiniPlayer> {
        self.players
            .with_untracked(|players| players.get(key).cloned())
    }

    /// Floats `tab` over `key`'s chat, as a reveal does.
    pub fn open(&self, key: &ThreadKey, tab: &str) {
        self.players.update(|players| {
            players.open(key, tab);
        });
    }
}

fn has_panel_tab(host: PanelHost, key: &ThreadKey, tab: &str) -> bool {
    host.panel(key.clone()).with_untracked(|panel| {
        panel.surfaces.iter().any(|surface| {
            matches!(&surface.content, SurfaceContent::Preview { resource_id: Some(id) } if id == tab)
        })
    })
}

/// How long a failed or ended preview-event subscription waits before following again.
const RESUBSCRIBE_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Follows the thread's preview sessions: fresh reveals float or come forward in the panel, and
/// a floating browser whose session ended closes (`followThread`). The web's preview state
/// outlives a failed subscription, so this subscribes again after one fails or ends.
fn follow<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: ThreadKey,
) {
    let service = stored(client.browser_preview(key.clone()));
    let access = signal(service.get().access());
    let mut changes = service.get().changes();
    watch(async move {
        while changes.next().await.is_some() {
            access.set(service.get().access());
        }
    });
    let preferences = stored(client.composer_preferences());
    let key = stored(key);
    effect(move || {
        if !matches!(access.get(), BrowserAccess::Connected { .. }) {
            return;
        }
        follow_sessions(service.get(), preferences.get(), host, players, key.get());
    });
}

/// Floats or brings forward what was revealed since `previous`, and closes a floating browser
/// whose session ended.
fn apply_reveals<P: Platform + Clone + 'static>(
    previous: &std::collections::BTreeMap<String, PreviewSessionSnapshot>,
    state: &ThreadPreview<()>,
    preferences: &t3_client::thread_views::composer::preferences::ComposerPreferences<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: &ThreadKey,
) {
    let auto_show = preferences.snapshot().browser_auto_show_floating_preview;
    let revealed: Vec<PreviewSessionSnapshot> =
        freshly_revealed(Some(previous), &state.sessions, |tab| {
            state.suppressed.contains(tab)
        })
        .into_iter()
        .cloned()
        .collect();
    for session in revealed {
        let tab = session.tab_id.0.clone();
        match reveal_action(&session, auto_show, has_panel_tab(host, key, &tab)) {
            Some(Reveal::Float(tab)) => {
                players.update(|players| {
                    players.open(key, &tab);
                });
            }
            Some(Reveal::Panel(tab)) => host.apply(key, Action::OpenBrowser(Some(tab))),
            None => {}
        }
    }
    players.update(|players| {
        players.follow_sessions(key, |tab| state.sessions.contains_key(tab));
    });
}

fn follow_sessions<P: Platform + Clone + 'static>(
    service: t3_client::preview::browser::BrowserPreview<P>,
    preferences: Rc<t3_client::thread_views::composer::preferences::ComposerPreferences<P>>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: ThreadKey,
) {
    watch(async move {
        // The sessions last seen: after a resubscription, what changed in between counts as
        // revealed; only the very first list is a baseline that reveals nothing.
        let mut seen: Option<std::collections::BTreeMap<String, PreviewSessionSnapshot>> = None;
        loop {
            follow_once(&service, &preferences, host, players, &key, &mut seen).await;
            // The subscription failed or ended: follow again shortly.
            timer(RESUBSCRIBE_DELAY).await;
        }
    });
}

/// One subscription: the list, then its events until it fails or ends.
async fn follow_once<P: Platform + Clone + 'static>(
    service: &t3_client::preview::browser::BrowserPreview<P>,
    preferences: &t3_client::thread_views::composer::preferences::ComposerPreferences<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: &ThreadKey,
    seen: &mut Option<std::collections::BTreeMap<String, PreviewSessionSnapshot>>,
) {
    let mut state = ThreadPreview::<()>::default();
    let mut events = service.events();
    let Ok(list) = service.list().await else {
        return;
    };
    state.reconcile(list);
    if let Some(before) = seen.as_ref() {
        apply_reveals(before, &state, preferences, host, players, key);
    }
    *seen = Some(state.sessions.clone());
    while let Some(Ok(event)) = events.next().await {
        let previous = state.sessions.clone();
        state.apply_event(event);
        apply_reveals(&previous, &state, preferences, host, players, key);
        *seen = Some(state.sessions.clone());
    }
}

fn overlay<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: ThreadKey,
    canvas: Signal<(f32, f32)>,
    obstacles: Memo<Obstacles>,
) -> impl IntoElement {
    follow(&client, host, players, key.clone());
    let thread = stored(key.clone());
    let tab =
        computed(move || players.with(|players| players.get(&thread.get())?.tab_id.clone().into()));
    let service = stored(client.browser_preview(key));
    view()
        .app_class(tw("pointer-events-none absolute inset-0 z-30"))
        .child(dynamic(move || {
            let tab: Option<String> = tab.get();
            untracked(|| {
                tab.map(|tab| player(service.get(), host, players, thread, tab, canvas, obstacles))
            })
        }))
}

/// `RESIZE_HANDLES`: the edges and corners a player is resized from, with the classes that place
/// each (written out whole, so the class check reads them).
const HANDLES: [(Direction, &str, &str); 8] = [
    (
        Direction::North,
        "absolute z-10 inset-x-0 -top-1 h-2",
        "Resize from top",
    ),
    (
        Direction::South,
        "absolute z-10 inset-x-0 -bottom-1 h-2",
        "Resize from bottom",
    ),
    (
        Direction::West,
        "absolute z-10 inset-y-0 -left-1 w-2",
        "Resize from left",
    ),
    (
        Direction::East,
        "absolute z-10 inset-y-0 -right-1 w-2",
        "Resize from right",
    ),
    (
        Direction::NorthWest,
        "absolute z-10 -left-2 -top-2 size-4",
        "Resize from top left",
    ),
    (
        Direction::NorthEast,
        "absolute z-10 -right-2 -top-2 size-4",
        "Resize from top right",
    ),
    (
        Direction::SouthWest,
        "absolute z-10 -bottom-2 -left-2 size-4",
        "Resize from bottom left",
    ),
    (
        Direction::SouthEast,
        "absolute z-10 -bottom-2 -right-2 size-4",
        "Resize from bottom right",
    ),
];

fn container(canvas: (f32, f32)) -> Size {
    Size {
        width: f64::from(canvas.0),
        height: f64::from(canvas.1),
    }
}

/// A drag the grip or a handle owns from the moment the finger lands, so its distance counts
/// from there, as the web's pointer capture does; it moves nothing before 6 points (`step`).
fn drag_claim() -> TouchClaim {
    TouchClaim::on_start().ask(|request: &ClaimRequest| request.claim())
}

/// The drag has moved far enough to act on (`stepPreviewMiniPlayerGesture`).
fn past_threshold(event: &ResponderEvent) -> bool {
    let delta = event.gesture.delta;
    delta.x.0.hypot(delta.y.0) >= 6.0
}

fn delta(event: &ResponderEvent) -> Position {
    Position {
        x: f64::from(event.gesture.delta.x.0),
        y: f64::from(event.gesture.delta.y.0),
    }
}

fn player<P: Platform + Clone + 'static>(
    service: t3_client::preview::browser::BrowserPreview<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    thread: Stored<ThreadKey>,
    tab: String,
    canvas: Signal<(f32, f32)>,
    obstacles: Memo<Obstacles>,
) -> AnyElement {
    let resolved = computed(move || {
        let stored = players.with(|players| players.get(&thread.get()).cloned());
        let stored = stored.as_ref();
        resolve_frame(
            stored.and_then(|player| player.width),
            stored.and_then(|player| player.position),
            SOURCE,
            container(canvas.get()),
            &obstacles.get(),
        )
    });
    // The frame a drag or resize shows while the finger is down; the store only learns the end.
    let live = signal(None::<Frame>);
    let start = signal(None::<Frame>);
    let frame = computed(move || live.get().unwrap_or_else(|| resolved.get()));
    let tab = stored(tab);
    let moved = signal(false);
    let begin = move |_: &ResponderEvent| {
        start.set(Some(resolved.get_untracked()));
        moved.set(false);
    };
    let cancel = move |_: &ResponderEvent| {
        start.set(None);
        live.set(None);
    };
    let moved_to = move |event: &ResponderEvent| {
        if !moved.get_untracked() && !past_threshold(event) {
            return None;
        }
        moved.set(true);
        let from = start.get_untracked()?;
        let delta = delta(event);
        let position = clamp_position(
            Position {
                x: from.x + delta.x,
                y: from.y + delta.y,
            },
            container(canvas.get_untracked()),
            Size {
                width: from.width,
                height: from.height,
            },
            &obstacles.get_untracked(),
        );
        Some(Frame {
            x: position.x,
            y: position.y,
            ..from
        })
    };
    let resized_to = move |direction: Direction, event: &ResponderEvent| {
        if !moved.get_untracked() && !past_threshold(event) {
            return None;
        }
        moved.set(true);
        let from = start.get_untracked()?;
        Some(resize(
            from,
            direction,
            delta(event),
            SOURCE,
            container(canvas.get_untracked()),
            &obstacles.get_untracked(),
        ))
    };
    let controls = StreamControls::new();
    let find = FindBar::new(controls);
    let surface = server_browser_surface(
        service,
        TrimmedNonEmptyString(tab.get()),
        controls,
        computed(|| None),
        find,
    );
    let close = move || {
        players.update(|players| {
            players.close(&thread.get());
        });
    };
    let open_in_panel = move || {
        // Read before closing: closing unmounts this player and what it owns.
        let key = thread.get();
        let tab = tab.get();
        players.update(|players| {
            players.close(&key);
        });
        host.apply(&key, Action::OpenBrowser(Some(tab)));
    };
    let mut player = view()
        .role(AccessibilityRole::Group)
        .label(SharedString::from(t("Floating browser preview")))
        .test_id("preview-mini-player")
        .app_class(tw(
            "pointer-events-auto absolute flex flex-col border border-border/80 bg-muted shadow-2xl",
        ))
        .rounded(px(CORNER_RADIUS as f32))
        .left(move || px(frame.get().x as f32))
        .top(move || px(frame.get().y as f32))
        .w(move || px(frame.get().width as f32))
        .h(move || px(frame.get().height as f32))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(2.0))
                .p(px(2.0))
                .app_class(tw("bg-popover/92"))
                .child(
                    // The grip: dragging it moves the player, kept clear of the chat's edges, the
                    // composer and the details card.
                    view()
                        .flex_1()
                        .h(px(24.0))
                        .test_id("preview-mini-player-grip")
                        .label(SharedString::from(t("Move floating preview")))
                        .app_class(tw("cursor-grab"))
                        .claim_touches(drag_claim())
                        .keep_touches(true)
                        .on_responder_grant(begin)
                        .on_responder_move(move |event: &ResponderEvent| {
                            live.set(moved_to(event));
                        })
                        .on_responder_release(move |event: &ResponderEvent| {
                            if let Some(frame) = moved_to(event) {
                                players.update(|players| {
                                    players.move_to(
                                        &thread.get(),
                                        &tab.get(),
                                        Position {
                                            x: frame.x,
                                            y: frame.y,
                                        },
                                    );
                                });
                            }
                            start.set(None);
                            live.set(None);
                        })
                        .on_responder_terminate(cancel),
                )
                .child(button(
                    ButtonContent::Label(t("Open in right panel")),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    open_in_panel,
                ))
                .child(button(
                    ButtonContent::Label(t("Close floating preview")),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    close,
                )),
        )
        .child(
            view()
                .flex_1()
                .min_h(px(0.0))
                .app_class(tw("overflow-hidden"))
                .child(surface),
        );
    for (direction, place, label) in HANDLES {
        player = player.child(
            view()
                .app_class(tw(place))
                .label(SharedString::from(t(label)))
                .test_id(&format!("preview-mini-player-resize-{direction:?}").to_lowercase())
                .claim_touches(drag_claim())
                .keep_touches(true)
                .on_responder_grant(begin)
                .on_responder_move(move |event: &ResponderEvent| {
                    live.set(resized_to(direction, event));
                })
                .on_responder_release(move |event: &ResponderEvent| {
                    if let Some(frame) = resized_to(direction, event) {
                        players.update(|players| {
                            players.resize(
                                &thread.get(),
                                &tab.get(),
                                frame.width,
                                Some(Position {
                                    x: frame.x,
                                    y: frame.y,
                                }),
                            );
                        });
                    }
                    start.set(None);
                    live.set(None);
                })
                .on_responder_terminate(cancel),
        );
    }
    player.into_element()
}
