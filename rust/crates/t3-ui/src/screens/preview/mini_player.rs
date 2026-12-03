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
            CORNER_RADIUS, MiniPlayers, Obstacles, Position, Reveal, Size, freshly_revealed,
            resolve_frame, reveal_action,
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

type Overlay = dyn Fn(ThreadKey, Signal<(f32, f32)>) -> AnyElement;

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
        let overlay: Rc<Overlay> = Rc::new(move |key, canvas| {
            overlay(client.clone(), host, players, key, canvas).into_element()
        });
        Self { players, overlay }
    }

    pub fn overlay(&self, key: ThreadKey, canvas: Signal<(f32, f32)>) -> AnyElement {
        (self.overlay)(key, canvas)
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

/// Follows the thread's preview sessions: fresh reveals float or come forward in the panel, and
/// a floating browser whose session ended closes (`followThread`).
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
        let service = service.get();
        let preferences = preferences.get();
        let key = key.get();
        follow_sessions(service, preferences, host, players, key);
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
        let mut state = ThreadPreview::<()>::default();
        let mut events = service.events();
        let Ok(list) = service.list().await else {
            return;
        };
        state.reconcile(list);
        let mut previous = state.sessions.clone();
        loop {
            match events.next().await {
                Some(Ok(event)) => {
                    state.apply_event(event);
                }
                _ => return,
            }
            let auto_show = preferences.snapshot().browser_auto_show_floating_preview;
            let revealed: Vec<PreviewSessionSnapshot> =
                freshly_revealed(Some(&previous), &state.sessions, |tab| {
                    state.suppressed.contains(tab)
                })
                .into_iter()
                .cloned()
                .collect();
            for session in revealed {
                let tab = session.tab_id.0.clone();
                match reveal_action(&session, auto_show, has_panel_tab(host, &key, &tab)) {
                    Some(Reveal::Float(tab)) => {
                        players.update(|players| {
                            players.open(&key, &tab);
                        });
                    }
                    Some(Reveal::Panel(tab)) => host.apply(&key, Action::OpenBrowser(Some(tab))),
                    None => {}
                }
            }
            players.update(|players| {
                players.follow_sessions(&key, |tab| state.sessions.contains_key(tab));
            });
            previous = state.sessions.clone();
        }
    });
}

fn overlay<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    key: ThreadKey,
    canvas: Signal<(f32, f32)>,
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
            untracked(|| tab.map(|tab| player(service.get(), host, players, thread, tab, canvas)))
        }))
}

fn player<P: Platform + Clone + 'static>(
    service: t3_client::preview::browser::BrowserPreview<P>,
    host: PanelHost,
    players: Signal<MiniPlayers<ThreadKey>>,
    thread: Stored<ThreadKey>,
    tab: String,
    canvas: Signal<(f32, f32)>,
) -> AnyElement {
    let frame = computed(move || {
        let (width, height) = canvas.get();
        let stored = players.with(|players| players.get(&thread.get()).cloned());
        let stored = stored.as_ref();
        resolve_frame(
            stored.and_then(|player| player.width),
            stored.and_then(|player| player.position),
            SOURCE,
            Size {
                width: f64::from(width),
                height: f64::from(height),
            },
            &Obstacles::default(),
        )
    });
    let tab_for_move = tab.clone();
    let tab_for_panel = tab.clone();
    let controls = StreamControls::new();
    let find = FindBar::new(controls);
    let surface = server_browser_surface(
        service,
        TrimmedNonEmptyString(tab.clone()),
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
        let key = thread.get();
        players.update(|players| {
            players.close(&key);
        });
        host.apply(&key, Action::OpenBrowser(Some(tab_for_panel.clone())));
    };
    view()
        .role(AccessibilityRole::Group)
        .label(SharedString::from(t("Floating browser preview")))
        .test_id("preview-mini-player")
        .app_class(tw(
            "pointer-events-auto absolute flex flex-col overflow-hidden border border-border/80 bg-muted shadow-2xl",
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
                    // The grip: dragging it moves the player, kept clear of the chat's edges.
                    view()
                        .flex_1()
                        .h(px(24.0))
                        .test_id("preview-mini-player-grip")
                        .label(SharedString::from(t("Move floating preview")))
                        .app_class(tw("cursor-grab"))
                        .on_pan_end(move |event: &PanEvent| {
                            if event.cancelled {
                                return;
                            }
                            let start = frame.get_untracked();
                            let key = thread.get();
                            let (width, height) = canvas.get_untracked();
                            let position = t3_client::preview::mini_player::clamp_position(
                                Position {
                                    x: start.x + f64::from(event.translation.x.0),
                                    y: start.y + f64::from(event.translation.y.0),
                                },
                                Size {
                                    width: f64::from(width),
                                    height: f64::from(height),
                                },
                                Size {
                                    width: start.width,
                                    height: start.height,
                                },
                                &Obstacles::default(),
                            );
                            players.update(|players| {
                                players.move_to(&key, &tab_for_move, position);
                            });
                        }),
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
        .child(view().flex_1().min_h(px(0.0)).child(surface))
        .into_element()
}
