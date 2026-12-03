//! Port of apps/web/src/components/ThreadTerminalDrawer.tsx ThreadTerminalDrawer, with
//! `PersistentThreadTerminals.tsx` PersistentThreadTerminalDrawer's wiring (composed by the
//! client's `TerminalSessions::drawer`) and the drawer's commands from
//! `components/chat/useChatTerminalActions.ts`.
//!
//! Departures, each forced by the tree:
//! - The top edge is NSH's `resize_handle` (native pointer capture and touch hit area) where the
//!   web draws its own `h-1.5 any-pointer-coarse:h-4` band.
//! - The height is capped by the window only: the chat column's height and the composer's
//!   overlay are the thread screen's to report, and it reports neither yet.
//! - The split panes are flex rows or columns of equal panes where the web uses a CSS grid of
//!   `repeat(n, minmax(0, 1fr))`, and `first:border-*-0` is decided by index.
use futures::StreamExt;
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{
    services::terminal_sessions::{Placement, TerminalDrawerLease, TerminalDrawerView},
    types::ThreadKey,
    view_logic::session::terminal_drawer::{
        ActionLabel, CloseConfirmation, DrawerDrag, DrawerLayout, DrawerPresentation, GroupKind,
        ResolvedGroup, TerminalLabel, action_label, clamp_drawer_height, close_confirmation,
        present_terminal_drawer, resolve_terminal_drawer_max_height, split_action_label,
    },
    view_logic::shell::terminal_state::Group,
};

use super::{
    dock::TerminalDock,
    session::{ViewportFocus, terminal_viewport},
};
use crate::screens::panel::{
    Action, PanelHost, PanelRegistration, Surface, SurfaceContent, SurfaceContext, SurfaceKind,
};
use crate::{
    i18n::{Value, t, tr},
    keys::bindings::{Keybindings, Scope},
    runtime::services::terminal::TerminalServices,
    theme::{cn, tw},
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::{ConfirmDialogOptions, ConfirmDialogVariant, request_confirm_dialog},
        icon::{Icon, icon_with_class},
        tabs::panel_tab_close_button,
        tooltip::{TooltipOptions, tooltip as hint, tooltip_create_handle},
    },
};

use crate::runtime::tasks::watch;

pub(super) type FocusSignal = Signal<Option<(ThreadKey, String)>>;

#[derive(Clone)]
pub(crate) struct TerminalFocusRequest(ThreadKey, FocusSignal);

impl TerminalFocusRequest {
    pub(crate) fn request(&self, key: &ThreadKey, terminal: &str) {
        if &self.0 == key {
            self.1.set(Some((key.clone(), terminal.to_owned())));
        }
    }
}

pub fn terminal_registration(
    services: TerminalServices,
    key: ThreadKey,
) -> crate::screens::panel::TerminalRegistration {
    let dock = use_context::<TerminalDock>();
    let focus = dock.map_or_else(|| signal(None), |dock| dock.focus);
    provide_context(TerminalFocusRequest(key.clone(), focus));
    crate::screens::panel::TerminalRegistration {
        control: terminal_control(services.clone(), key, focus),
        render: Rc::new(move |key| {
            if let Some(dock) = dock {
                dock.slot(key).into_element()
            } else {
                let active = computed(|| true);
                thread_terminal_drawer(
                    services.clone(),
                    key,
                    DrawerVisibility {
                        focus,
                        active,
                        visible: active,
                        retained: None,
                        dock_height: None,
                    },
                )
                .into_element()
            }
        }),
    }
}

fn toggle_drawer(
    services: &TerminalServices,
    key: &ThreadKey,
    focus: FocusSignal,
    tasks: crate::runtime::tasks::TaskOwner,
) {
    if let Some((_, opened)) = services.0.toggle(key) {
        tasks.spawn(async move {
            let _ = opened.await;
        });
    }
    focus.set(
        services
            .0
            .active_terminal(key)
            .map(|terminal| (key.clone(), terminal)),
    );
}

/// The header's terminal toggle for `key`: open while the thread's drawer is, available with read
/// or operate access, as the web's `terminal.toggle` is.
fn terminal_control(
    services: TerminalServices,
    key: ThreadKey,
    focus_request: FocusSignal,
) -> crate::screens::thread::header::TerminalControl {
    let state = {
        let key = key.clone();
        move |services: &TerminalServices| {
            (
                services.0.is_open(&key),
                services.0.can_read(&key) || services.0.can_operate(&key),
            )
        }
    };
    let current = signal(state(&services));
    {
        let services = services.clone();
        let state = state.clone();
        watch(async move {
            let _ = services.0.load().await;
            current.set(state(&services));
            let mut changes = services.0.ui_changes();
            while changes.next().await.is_some() {
                let next = state(&services);
                if current.get_untracked() != next {
                    current.set(next);
                }
            }
        });
    }
    let tasks = crate::runtime::tasks::TaskOwner::here();
    crate::screens::thread::header::TerminalControl {
        open: Prop::bind(move || current.get().0),
        available: Prop::bind(move || current.get().1),
        on_toggle: Rc::new(move || toggle_drawer(&services, &key, focus_request, tasks)),
    }
}

/// A terminal's name for display.
pub fn terminal_label_text(label: &TerminalLabel) -> String {
    match label {
        TerminalLabel::Numbered(number) => tr(
            "Terminal {number}",
            &[("number", Value::Text(number.clone()))],
        ),
        TerminalLabel::Text(text) => text.clone(),
    }
}

fn split_label(label: ActionLabel, vertical: bool) -> String {
    match (label, vertical) {
        (ActionLabel::Limit(max), false) => tr(
            "Split Terminal Horizontally (max {max} per group)",
            &[("max", Value::Int(max as i64))],
        ),
        (ActionLabel::Limit(max), true) => tr(
            "Split Terminal Vertically (max {max} per group)",
            &[("max", Value::Int(max as i64))],
        ),
        (ActionLabel::Shortcut(shortcut), false) => tr(
            "Split Terminal Horizontally ({shortcut})",
            &[("shortcut", Value::Text(shortcut))],
        ),
        (ActionLabel::Shortcut(shortcut), true) => tr(
            "Split Terminal Vertically ({shortcut})",
            &[("shortcut", Value::Text(shortcut))],
        ),
        (ActionLabel::Plain, false) => t("Split Terminal Horizontally"),
        (ActionLabel::Plain, true) => t("Split Terminal Vertically"),
    }
}

fn new_label(label: ActionLabel) -> String {
    match label {
        ActionLabel::Shortcut(shortcut) => tr(
            "New Terminal ({shortcut})",
            &[("shortcut", Value::Text(shortcut))],
        ),
        _ => t("New Terminal"),
    }
}

fn close_label(label: ActionLabel) -> String {
    match label {
        ActionLabel::Shortcut(shortcut) => tr(
            "Close Terminal ({shortcut})",
            &[("shortcut", Value::Text(shortcut))],
        ),
        _ => t("Close Terminal"),
    }
}

fn close_tab_label(label: &str, shortcut: Option<&str>) -> String {
    match shortcut {
        Some(shortcut) => tr(
            "Close {label} ({shortcut})",
            &[
                ("label", Value::Text(label.into())),
                ("shortcut", Value::Text(shortcut.into())),
            ],
        ),
        None => tr("Close {label}", &[("label", Value::Text(label.into()))]),
    }
}

/// `lib/terminalCloseConfirm.ts`: the question, title and description on two lines.
fn close_confirmation_message(confirmation: &CloseConfirmation) -> String {
    match confirmation {
        CloseConfirmation::One(label) => format!(
            "{}\n{}",
            tr(
                "Close terminal \"{label}\"?",
                &[("label", Value::Text(label.clone()))]
            ),
            t("This stops the running process and clears its history.")
        ),
        CloseConfirmation::Many(labels) => format!(
            "{}\n{}",
            tr(
                "Close {count} terminals?",
                &[("count", Value::Int(labels.len() as i64))]
            ),
            tr(
                "This stops their running processes and clears their histories: {labels}.",
                &[(
                    "labels",
                    Value::Text(
                        labels
                            .iter()
                            .map(|label| format!("\"{label}\""))
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                )]
            )
        ),
    }
}

/// The drawer's state and actions, shared by its parts.
#[derive(Clone)]
struct Drawer {
    services: TerminalServices,
    key: ThreadKey,
    view: Signal<Rc<TerminalDrawerView>>,
    presentation: Memo<Rc<DrawerPresentation>>,
    focus_request: FocusSignal,
    active: Memo<bool>,
    visible: Memo<bool>,
    dock_height: Option<Signal<Option<(ThreadKey, f32)>>>,
    panel: Option<SurfaceContext>,
    // Tabs and toolbar controls go with the terminals they open and close.
    tasks: crate::runtime::tasks::TaskOwner,
}

impl Drawer {
    fn can_operate(&self) -> bool {
        self.view.with(|view| view.can_operate)
    }
    fn label(&self, terminal: &str) -> String {
        terminal_label_text(&self.view.with_untracked(|view| view.label(terminal)))
    }
    fn request_focus(&self, terminal: Option<String>) {
        if self.active.get_untracked() {
            self.focus_request
                .set(terminal.map(|terminal| (self.key.clone(), terminal)));
        }
    }
    fn launch(&self, placement: Placement) {
        if !self.services.0.can_operate(&self.key) {
            return;
        }
        let was_active = self.active.get_untracked();
        let launched = if let Some(panel) = &self.panel {
            let panel = panel.clone();
            let surface = panel
                .surface
                .with_untracked(|surface| surface.as_ref().map(|surface| surface.id.clone()));
            self.services.0.launch_in_panel(
                &self.key,
                Box::new(move |terminal| {
                    let action = match (placement, surface) {
                        (Placement::Split | Placement::SplitVertical, Some(surface)) => {
                            Action::SplitTerminal {
                                surface,
                                terminal: terminal.to_owned(),
                                vertical: placement == Placement::SplitVertical,
                            }
                        }
                        _ => Action::OpenSurface(Surface::terminal(terminal)),
                    };
                    panel.host.apply(&panel.thread, action);
                }),
                None,
            )
        } else {
            self.services.0.launch(&self.key, placement, None)
        };
        if let Some((terminal, opened)) = launched {
            if was_active {
                self.focus_request.set(Some((self.key.clone(), terminal)));
            }
            self.tasks.spawn(async move {
                let _ = opened.await;
            });
        }
    }
    fn split(&self, vertical: bool) {
        if !self.can_operate() || self.presentation.with(|p| p.split_limit_reached) {
            return;
        }
        self.launch(if vertical {
            Placement::SplitVertical
        } else {
            Placement::Split
        });
    }
    fn activate(&self, terminal: &str) {
        if let Some(panel) = &self.panel {
            if let Some(surface) = panel
                .surface
                .with_untracked(|surface| surface.as_ref().map(|surface| surface.id.clone()))
            {
                panel.host.apply(
                    &self.key,
                    Action::ActivateTerminal {
                        surface,
                        terminal: terminal.to_owned(),
                    },
                );
                self.request_focus(Some(terminal.to_owned()));
            }
        } else {
            self.services.0.activate(&self.key, terminal);
            self.request_focus(self.services.0.active_terminal(&self.key));
        }
    }
    /// Closes without asking: the shell already ended.
    fn close(&self, terminal: &str) {
        if self.panel.is_some() {
            self.finish_close(
                terminal,
                self.services.0.prepare_panel_close(&self.key, terminal),
            );
        } else if let Some(closing) = self.services.0.close_terminal(&self.key, terminal) {
            self.request_focus(self.services.0.active_terminal(&self.key));
            self.tasks.spawn(closing);
        }
    }
    fn finish_close(
        &self,
        terminal: &str,
        close: t3_client::services::terminal_sessions::DeferredTerminalClose,
    ) {
        match close() {
            Ok(closing) => {
                if let Some(panel) = &self.panel {
                    let surface = panel.surface.with_untracked(|surface| {
                        let surface = surface.as_ref()?;
                        match &surface.content {
                            SurfaceContent::Terminal { terminal_ids, .. }
                                if terminal_ids.iter().any(|id| id == terminal) =>
                            {
                                Some(surface.id.clone())
                            }
                            _ => None,
                        }
                    });
                    let Some(surface) = surface else { return };
                    let was_visible = self.visible.get_untracked();
                    panel.host.apply(
                        &self.key,
                        Action::CloseTerminal {
                            surface,
                            terminal: terminal.to_owned(),
                        },
                    );
                    if was_visible {
                        focus_panel_terminal(panel.host, &self.key, self.focus_request);
                    }
                } else {
                    self.request_focus(self.services.0.active_terminal(&self.key));
                }
                self.tasks.spawn(closing);
            }
            Err(error) => {
                crate::ui::toast::report_session_refusal(&error);
            }
        }
    }
    fn confirm_close(&self, terminal: &str) {
        if !self.can_operate() {
            return;
        }
        let Some(confirmation) = close_confirmation(vec![self.label(terminal)]) else {
            return;
        };
        let answer = request_confirm_dialog(
            close_confirmation_message(&confirmation),
            Some(ConfirmDialogOptions {
                variant: ConfirmDialogVariant::Destructive,
                initial_focus: None,
            }),
        );
        let close = if self.panel.is_some() {
            self.services.0.prepare_panel_close(&self.key, terminal)
        } else {
            self.services.0.prepare_close(&self.key, terminal)
        };
        let drawer = self.clone();
        let terminal = terminal.to_owned();
        self.tasks.spawn(async move {
            let confirmed = match answer {
                Some(answer) => answer.await,
                None => true,
            };
            if confirmed {
                drawer.finish_close(&terminal, close);
            }
        });
    }
}

pub(super) struct DrawerVisibility {
    pub focus: FocusSignal,
    pub active: Memo<bool>,
    pub visible: Memo<bool>,
    pub retained: Option<Memo<bool>>,
    pub dock_height: Option<Signal<Option<(ThreadKey, f32)>>>,
}

/// The drawer of the thread `key`: shown while its drawer is open and its project resolves.
pub(super) fn thread_terminal_drawer(
    services: TerminalServices,
    key: ThreadKey,
    visibility: DrawerVisibility,
) -> impl IntoElement {
    {
        let services = services.clone();
        watch(async move {
            let _ = services.0.load().await;
        });
    }
    let DrawerVisibility {
        focus: focus_request,
        active,
        visible,
        retained,
        dock_height,
    } = visibility;
    let state = watch_drawer(services.0.drawer(&key, None));
    let presentation = computed(move || {
        state.with(|view| {
            Rc::new(present_terminal_drawer(
                &view.terminal_ids,
                &view.ui.active_terminal_id,
                &view.ui.terminal_groups,
                &view.ui.active_terminal_group_id,
            ))
        })
    });
    let drawer = Drawer {
        services,
        key,
        view: state,
        presentation,
        focus_request,
        active,
        visible,
        dock_height,
        panel: None,
        tasks: crate::runtime::tasks::TaskOwner::here(),
    };
    let keys = use_context::<Keybindings>();
    if let Some(keys) = keys {
        register_commands(keys, drawer.clone(), None);
    }
    let shown = computed(move || {
        state.with(|view| {
            retained.map_or_else(|| view.ui.terminal_open, |open| open.get())
                && view.project_root.is_some()
                && view.cwd.is_some()
        })
    });
    if let Some(height) = dock_height {
        let key = drawer.key.clone();
        effect(move || {
            if active.get() && !shown.get() {
                height.set(Some((key.clone(), 0.0)));
            }
        });
    }
    view().app_class(tw("flex shrink-0 flex-col")).child(when(
        move || shown.get(),
        move || drawer_body(drawer.clone(), keys),
    ))
}

fn watch_drawer(lease: TerminalDrawerLease) -> Signal<Rc<TerminalDrawerView>> {
    let state = signal(Rc::new(lease.view()));
    let mut changes = lease.changes();
    watch(async move {
        while changes.next().await.is_some() {
            let next = lease.view();
            if state.with_untracked(|current| **current != next) {
                state.set(Rc::new(next));
            }
        }
    });
    state
}

pub(crate) fn panel_registration(
    services: TerminalServices,
    key: ThreadKey,
    host: PanelHost,
) -> PanelRegistration {
    use crate::i18n::Text as I18nText;
    use crate::runtime::tasks::TaskOwner;

    let panel = host.panel(key.clone());
    let can_open = signal(services.0.can_operate(&key));
    let changes = services.0.ui_changes();
    {
        let (services, key) = (services.clone(), key.clone());
        effect(move || {
            let ids = panel.with(terminal_panel_ids);
            services.0.set_panel_ids(&key, ids);
        });
    }
    {
        let (services, key) = (services.clone(), key.clone());
        let store_updates = crate::runtime::rt()
            .store
            .store()
            .subscribe_environment(&key.environment);
        watch(async move {
            use futures::stream::select;
            let mut changes = select(changes, store_updates.map(|_| ()));
            while changes.next().await.is_some() {
                can_open.set(services.0.can_operate(&key));
            }
        });
    }
    let tasks = TaskOwner::here();
    let focus =
        use_context::<TerminalFocusRequest>().map_or_else(|| signal(None), |request| request.1);
    let open = services.clone();
    let close = services.clone();
    let mut registration = PanelRegistration::new(
        SurfaceKind::Terminal,
        Prop::bind(move || {
            (!can_open.get()).then(|| {
                I18nText::from("Terminal surfaces are only available from a project thread.")
            })
        }),
        move |key| {
            let target = key.clone();
            let launched = open.0.launch_in_panel(
                &key,
                Box::new(move |id| {
                    host.apply(&target, Action::OpenSurface(Surface::terminal(id)));
                }),
                None,
            );
            if let Some((id, opened)) = launched {
                focus.set(Some((key, id)));
                tasks.spawn(async move {
                    let _ = opened.await;
                });
            }
        },
        move |ctx| panel_body(services.clone(), ctx, focus, tasks).into_element(),
    );
    registration.terminal_close = Some(Rc::new(move |terminals, finish| {
        if !close.0.can_operate(&key) {
            return;
        }
        let labels = terminals
            .iter()
            .map(|id| {
                terminal_label_text(
                    &t3_client::view_logic::session::terminal_drawer::terminal_label(id),
                )
            })
            .collect();
        let Some(confirmation) = close_confirmation(labels) else {
            return;
        };
        let answer = request_confirm_dialog(
            close_confirmation_message(&confirmation),
            Some(ConfirmDialogOptions {
                variant: ConfirmDialogVariant::Destructive,
                initial_focus: None,
            }),
        );
        let previously_active = host.active_panel_terminal(&key);
        let prepared = terminals
            .iter()
            .map(|terminal| close.0.prepare_panel_close(&key, terminal))
            .collect::<Vec<_>>();
        let key = key.clone();
        tasks.spawn(async move {
            let confirmed = match answer {
                Some(answer) => answer.await,
                None => true,
            };
            if !confirmed {
                return;
            }
            match prepared
                .into_iter()
                .map(|close| close())
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(closings) if finish() => {
                    if host.active_panel_terminal(&key) != previously_active {
                        focus_panel_terminal(host, &key, focus);
                    }
                    futures::future::join_all(closings).await;
                }
                Ok(_) => {}
                Err(error) => {
                    crate::ui::toast::report_session_refusal(&error);
                }
            }
        });
    }));
    registration
}

fn focus_panel_terminal(host: PanelHost, key: &ThreadKey, focus: FocusSignal) {
    focus.set(
        host.active_panel_terminal(key)
            .map(|terminal| (key.clone(), terminal)),
    );
}

pub(crate) fn terminal_panel_ids(panel: &crate::screens::panel::Panel) -> Vec<String> {
    panel
        .surfaces
        .iter()
        .filter_map(|surface| match &surface.content {
            SurfaceContent::Terminal { terminal_ids, .. } => Some(terminal_ids.as_slice()),
            _ => None,
        })
        .flatten()
        .cloned()
        .collect()
}

fn panel_body(
    services: TerminalServices,
    panel: SurfaceContext,
    focus_request: FocusSignal,
    tasks: crate::runtime::tasks::TaskOwner,
) -> impl IntoElement {
    let state = watch_drawer(services.0.panel_terminals(&panel.thread));
    let surface = panel.surface;
    let presentation = computed(move || {
        let group = surface.with(|surface| {
            let surface = surface.as_ref()?;
            let SurfaceContent::Terminal {
                terminal_ids,
                active_terminal_id,
                split_direction,
                ..
            } = &surface.content
            else {
                return None;
            };
            Some((
                Group {
                    id: surface.id.clone(),
                    terminal_ids: terminal_ids.clone(),
                    split_direction: split_direction.clone(),
                },
                active_terminal_id.clone(),
            ))
        });
        Rc::new(match group {
            Some((group, active)) => present_terminal_drawer(
                &group.terminal_ids,
                &active,
                std::slice::from_ref(&group),
                &group.id,
            ),
            None => present_terminal_drawer(&[], "", &[], ""),
        })
    });
    let visible = panel.visible;
    let focused = signal(false);
    let drawer = Drawer {
        services,
        key: panel.thread.clone(),
        view: state,
        presentation,
        focus_request,
        active: visible,
        visible,
        dock_height: None,
        panel: Some(panel),
        tasks,
    };
    let keys = use_context::<Keybindings>();
    let aside = element_ref();
    if let Some(keys) = keys {
        keys.context.focus_within(aside, "terminalFocus");
        keys.context.focus_within(aside, "terminalPanelFocus");
        aside.on_focus_in(move || focused.set(true));
        aside.on_focus_out(move || focused.set(false));
        register_commands(keys, drawer.clone(), Some(focused));
    }
    let labels = action_labels(presentation, keys);
    view()
        .element_ref(&aside)
        .test_id("right-panel-terminal")
        .app_class(tw(
            "relative flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden",
        ))
        .child(when(
            move || visible.get(),
            move || terminal_panes(drawer.clone(), labels.clone()),
        ))
}

/// `useChatTerminalActions.ts`'s drawer chords, while the drawer is mounted.
fn register_commands(keys: Keybindings, drawer: Drawer, panel_focus: Option<Signal<bool>>) {
    let toggle = drawer.clone();
    let split = drawer.clone();
    let vertical = drawer.clone();
    let new = drawer.clone();
    let active = drawer.active;
    let close = drawer;
    keys.register(
        Scope {
            when: Rc::new(move |_| {
                active.get_untracked() && panel_focus.is_none_or(|focused| focused.get_untracked())
            }),
            ..Scope::default()
        }
        .command("terminal.toggle", move |event| {
            if toggle.panel.is_some() {
                return false;
            }
            let open = toggle.view.with_untracked(|view| view.ui.terminal_open);
            if !open
                && !toggle.services.0.can_read(&toggle.key)
                && !toggle.services.0.can_operate(&toggle.key)
            {
                return false;
            }
            event.claim();
            toggle_drawer(
                &toggle.services,
                &toggle.key,
                toggle.focus_request,
                toggle.tasks,
            );
            true
        })
        .command("terminal.split", move |event| {
            if (split.panel.is_none() && keys.context.read().get("terminalPanelFocus"))
                || !split.services.0.can_operate(&split.key)
            {
                return false;
            }
            event.claim();
            split.split(false);
            true
        })
        .command("terminal.splitVertical", move |event| {
            if (vertical.panel.is_none() && keys.context.read().get("terminalPanelFocus"))
                || !vertical.services.0.can_operate(&vertical.key)
            {
                return false;
            }
            event.claim();
            vertical.split(true);
            true
        })
        .command("terminal.new", move |event| {
            if (new.panel.is_none() && keys.context.read().get("terminalPanelFocus"))
                || !new.services.0.can_operate(&new.key)
            {
                return false;
            }
            event.claim();
            new.launch(Placement::New);
            true
        })
        .command("terminal.close", move |event| {
            if (close.panel.is_none() && keys.context.read().get("terminalPanelFocus"))
                || !close.services.0.can_operate(&close.key)
            {
                return false;
            }
            event.claim();
            let (open, active) = close
                .view
                .with_untracked(|view| (view.ui.terminal_open, view.ui.active_terminal_id.clone()));
            if close.panel.is_some() {
                close.confirm_close(
                    &close
                        .presentation
                        .with_untracked(|p| p.active_terminal_id.clone()),
                );
            } else if open {
                close.confirm_close(&active);
            }
            true
        }),
    );
}

fn action_labels(
    presentation: Memo<Rc<DrawerPresentation>>,
    keys: Option<Keybindings>,
) -> ActionLabels {
    let shortcut =
        move |command: &'static str| move || keys.and_then(|keys| keys.shortcut_label(command));
    let split_shortcut = shortcut("terminal.split");
    let vertical_shortcut = shortcut("terminal.splitVertical");
    let new_shortcut = shortcut("terminal.new");
    let close_shortcut = shortcut("terminal.close");
    let limit = move || presentation.with(|p| p.split_limit_reached);
    ActionLabels {
        split: Rc::new(move || {
            split_label(
                split_action_label(limit(), split_shortcut().as_deref()),
                false,
            )
        }),
        vertical: Rc::new(move || {
            split_label(
                split_action_label(limit(), vertical_shortcut().as_deref()),
                true,
            )
        }),
        new: Rc::new(move || new_label(action_label(new_shortcut().as_deref()))),
        close: Rc::new(move || close_label(action_label(close_shortcut().as_deref()))),
        close_shortcut: Rc::new(close_shortcut),
    }
}

fn drawer_body(drawer: Drawer, keys: Option<Keybindings>) -> impl IntoElement {
    let presentation = drawer.presentation;
    let labels = action_labels(presentation, keys);
    let window_height = move || f64::from(window().height.0);
    let drag_height = signal(None::<f64>);
    let drag = stored(None::<DrawerDrag>);
    let state = drawer.view;
    let max_height = move || {
        resolve_terminal_drawer_max_height(&DrawerLayout {
            viewport_height: window_height(),
            ..Default::default()
        })
    };
    let drawer_height =
        move || clamp_drawer_height(state.with(|v| v.ui.terminal_height), max_height());
    let height = move || px(drag_height.get().unwrap_or_else(drawer_height) as f32);

    if let Some(dock_height) = drawer.dock_height {
        let key = drawer.key.clone();
        let active = drawer.active;
        effect(move || {
            if active.get() {
                dock_height.set(Some((key.clone(), height().0)));
            }
        });
    }

    let aside = element_ref();
    let visible = drawer.visible;
    if let Some(keys) = keys {
        keys.context.focus_within(aside, "terminalFocus");
    }
    let resize_drawer = drawer.clone();
    let resize_handle = nsh_base::resize_handle()
        .axis(nsh_core::geometry::Axis::Vertical)
        .edge(Some(nsh_base::HandleEdge::Leading))
        .disabled(move || !visible.get())
        .accessibility_label(Some(SharedString::from(t("Resize terminal"))))
        .on_drag_start(move || {
            drag.replace(Some(DrawerDrag::start(0.0, drawer_height())));
        })
        .on_drag_move(move |offset: &Points| {
            let moved = drag.with(|drag| {
                drag.as_mut()
                    .and_then(|drag| drag.move_to(f64::from(offset.0), max_height()))
            });
            if let Some(height) = moved {
                drag_height.set(Some(height));
            }
        })
        .on_drag_end(move |offset: &Points| {
            let ended = drag.replace(None);
            drag_height.set(None);
            let Some(mut ended) = ended else { return };
            ended.move_to(f64::from(offset.0), max_height());
            let stored = state.with_untracked(|v| v.ui.terminal_height);
            if let Some(height) = ended.end(stored) {
                resize_drawer
                    .services
                    .0
                    .set_height(&resize_drawer.key, height);
            }
        });

    let empty_drawer = drawer.clone();
    let filled_drawer = drawer.clone();
    let has_terminals = computed(move || presentation.with(|p| !p.terminal_ids.is_empty()));
    view()
        .element_ref(&aside)
        .test_id("thread-terminal-drawer")
        .accessibility_elements_hidden(move || !visible.get())
        .app_class(tw("relative flex min-w-0 flex-col overflow-hidden bg-background z-45 shrink-0 border-t border-border/80"))
        .h(height)
        .child(resize_handle)
        .child(dynamic(move || {
            if has_terminals.get() {
                let (drawer, labels) = (filled_drawer.clone(), labels.clone());
                untracked(|| terminal_panes(drawer, labels).into_element())
            } else {
                let drawer = empty_drawer.clone();
                let new = labels.new.clone();
                untracked(|| empty_state(drawer, new).into_element())
            }
        }))
}

#[derive(Clone)]
struct ActionLabels {
    split: Rc<dyn Fn() -> String>,
    vertical: Rc<dyn Fn() -> String>,
    new: Rc<dyn Fn() -> String>,
    close: Rc<dyn Fn() -> String>,
    close_shortcut: Rc<dyn Fn() -> Option<String>>,
}

fn empty_state(drawer: Drawer, label: Rc<dyn Fn() -> String>) -> impl IntoElement {
    let visible = drawer.visible;
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col items-center justify-center gap-3 px-4 py-6 text-center text-sm text-muted-foreground"))
        .child(text(t("No terminal sessions for this thread yet.")))
        .child(dynamic(move || {
            let drawer = drawer.clone();
            let label = label();
            let disabled = drawer.clone();
            untracked(move || {
                button(
                    ButtonContent::Label(label),
                    ButtonVariant::Outline,
                    ButtonSize::Xs,
                    move || !visible.get() || !disabled.can_operate(),
                    move || {
                        if drawer.can_operate() {
                            drawer.launch(Placement::New);
                        }
                    },
                )
                .into_element()
            })
        }))
}

fn terminal_panes(drawer: Drawer, labels: ActionLabels) -> impl IntoElement {
    let presentation = drawer.presentation;
    let has_sidebar = computed(move || presentation.with(|p| p.has_sidebar));
    let visible = drawer.visible;
    let bar_drawer = drawer.clone();
    let bar_labels = labels.clone();
    let sidebar_drawer = drawer.clone();
    view()
        .app_class(tw("flex min-h-0 w-full flex-1 flex-col"))
        .child(dynamic(move || {
            (!has_sidebar.get() && visible.get()).then(|| {
                let (drawer, labels) = (bar_drawer.clone(), bar_labels.clone());
                untracked(|| floating_actions(drawer, labels).into_element())
            })
        }))
        .child(
            view().app_class(tw("min-h-0 w-full flex-1")).child(
                view()
                    .app_class(move || {
                        Some(tw(&cn([
                            Some("flex h-full min-h-0 bg-(--terminal-background)"),
                            has_sidebar.get().then_some("gap-1.5"),
                        ])))
                    })
                    .child(
                        view()
                            .app_class(tw("min-w-0 flex-1"))
                            .child(terminal_split_panes(drawer)),
                    )
                    .child(dynamic(move || {
                        has_sidebar.get().then(|| {
                            if visible.get() {
                                let (drawer, labels) = (sidebar_drawer.clone(), labels.clone());
                                untracked(|| terminal_sidebar(drawer, labels).into_element())
                            } else {
                                view().app_class(tw("w-36 min-w-36")).into_element()
                            }
                        })
                    })),
            ),
        )
}

/// Port of TerminalActionButton: an icon button whose label is its tooltip.
fn terminal_action_button(
    label: Rc<dyn Fn() -> String>,
    class: impl Fn() -> String + 'static,
    disabled: impl Fn() -> bool + 'static,
    on_click: impl Fn() + 'static,
    glyph: Icon,
) -> impl IntoElement {
    let disabled = Rc::new(disabled);
    let (dimmed, inert) = (disabled.clone(), disabled);
    let (accessible, tooltip) = (label.clone(), label);
    nsh_base::button()
        .accessibility_label(move || Some(SharedString::from(accessible())))
        .on_press(move || {
            if !inert() {
                on_click();
            }
        })
        .app_class(move || {
            Some(tw(&cn([
                Some(class().as_str()),
                dimmed().then_some("opacity-64 cursor-not-allowed"),
            ])))
        })
        .child(icon_with_class(glyph, "size-3.25"))
        .child(hint(
            tooltip_create_handle(),
            TooltipOptions {
                side: nsh_core::prelude::Placement::Bottom,
                side_offset: 6.0,
                ..Default::default()
            },
            text(move || tooltip()),
        ))
}

fn floating_actions(drawer: Drawer, labels: ActionLabels) -> impl IntoElement {
    let presentation = drawer.presentation;
    let limit = move || presentation.with(|p| p.split_limit_reached);
    let split_class = move || {
        cn([
            Some("p-1 text-foreground/90 transition-colors"),
            Some(if limit() {
                "cursor-not-allowed opacity-64 hover:bg-transparent"
            } else {
                "hover:bg-accent"
            }),
        ])
    };
    let (a, b, c, d) = (
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
    );
    let (da, db, dc, dd) = (drawer.clone(), drawer.clone(), drawer.clone(), drawer);
    view()
        .test_id("thread-terminal-toolbar")
        .app_class(tw("pointer-events-none absolute right-2 top-2 z-20"))
        .child(
            view()
                .app_class(tw("pointer-events-auto inline-flex items-center overflow-hidden rounded-md border border-border/80 bg-background shadow-xs"))
                .child(terminal_action_button(
                    labels.split.clone(),
                    split_class,
                    move || !da.can_operate(),
                    move || a.split(false),
                    Icon::SquareSplitHorizontal,
                ))
                .child(view().app_class(tw("h-4 w-px bg-border/80")))
                .child(terminal_action_button(
                    labels.vertical.clone(),
                    split_class,
                    move || !db.can_operate(),
                    move || b.split(true),
                    Icon::SquareSplitVertical,
                ))
                .child(view().app_class(tw("h-4 w-px bg-border/80")))
                .child(terminal_action_button(
                    labels.new.clone(),
                    || "p-1 text-foreground/90 transition-colors hover:bg-accent".into(),
                    move || !dc.can_operate(),
                    move || {
                        if c.can_operate() {
                            c.launch(Placement::New);
                        }
                    },
                    Icon::Plus,
                ))
                .child(view().app_class(tw("h-4 w-px bg-border/80")))
                .child(terminal_action_button(
                    labels.close.clone(),
                    || "p-1 text-foreground/90 transition-colors hover:bg-accent".into(),
                    move || !dd.can_operate(),
                    move || {
                        let active = d.presentation.with_untracked(|p| p.active_terminal_id.clone());
                        d.confirm_close(&active);
                    },
                    Icon::Trash2,
                )),
        )
}

#[derive(Clone, PartialEq)]
struct Pane {
    terminal: String,
    label: String,
    active: bool,
    launch: Option<t3_client::services::terminal_sessions::TerminalLaunch>,
}

/// Port of TerminalSplitPanes: the active group's terminals side by side or stacked.
fn terminal_split_panes(drawer: Drawer) -> impl IntoElement {
    let presentation = drawer.presentation;
    let view_signal = drawer.view;
    let panes = computed(move || {
        let presentation = presentation.get();
        view_signal.with(|view| {
            presentation
                .visible_terminal_ids
                .iter()
                .map(|terminal| Pane {
                    terminal: terminal.clone(),
                    label: terminal_label_text(&view.label(terminal)),
                    active: *terminal == presentation.active_terminal_id,
                    launch: view.launch(terminal),
                })
                .collect::<Vec<_>>()
        })
    });
    let vertical = computed(move || presentation.with(|p| p.vertical));
    view()
        .app_class(move || {
            Some(tw(if vertical.get() {
                "flex flex-col h-full w-full min-w-0 gap-0 overflow-hidden"
            } else {
                "flex h-full w-full min-w-0 gap-0 overflow-hidden"
            }))
        })
        .child(each(
            move || panes.get(),
            // A new launch (directory, worktree or environment) is a new session.
            |pane| format!("{}\u{0}{:?}", pane.terminal, pane.launch),
            move |pane, index| {
                let drawer = drawer.clone();
                let first = pane.get_untracked();
                let activate = drawer.clone();
                let terminal = first.terminal.clone();
                let exited = {
                    let drawer = drawer.clone();
                    let terminal = terminal.clone();
                    Rc::new(move || drawer.close(&terminal)) as Rc<dyn Fn()>
                };
                let target = terminal.clone();
                let pending = drawer.focus_request;
                let key = drawer.key.clone();
                let visible = drawer.visible;
                let ready = computed(move || {
                    visible.get()
                        && pending.with(|request| {
                            request.as_ref().is_some_and(|(thread, terminal)| {
                                *thread == key && *terminal == target
                            })
                        })
                        && pane.with(|pane| pane.active)
                        && view_signal.with(|view| view.can_operate)
                });
                let content = match first.launch {
                    Some(launch) => terminal_viewport(
                        drawer.services.clone(),
                        drawer.key.clone(),
                        terminal.clone(),
                        first.label.clone(),
                        launch,
                        ViewportFocus {
                            ready,
                            visible: Some(visible),
                            consumed: Some(Rc::new(move || pending.set(None))),
                        },
                        exited,
                    )
                    .into_element(),
                    None => view().into_element(),
                };
                view()
                    .app_class(move || {
                        let (active, first) = (pane.with(|p| p.active), index.get() == 0);
                        Some(tw(&cn([
                            Some("min-h-0 min-w-0 flex-1"),
                            (!first).then_some(if vertical.get() {
                                "border-t"
                            } else {
                                "border-l"
                            }),
                            Some(if active {
                                "border-border"
                            } else {
                                "border-border/70"
                            }),
                        ])))
                    })
                    .on_press_down(move || {
                        if !pane.with_untracked(|p| p.active) {
                            activate.activate(&terminal);
                        }
                    })
                    .child(view().app_class(tw("h-full")).child(content))
            },
        ))
}

fn terminal_sidebar(drawer: Drawer, labels: ActionLabels) -> impl IntoElement {
    let presentation = drawer.presentation;
    let limit = move || presentation.with(|p| p.split_limit_reached);
    let split_class = move |bordered: bool| {
        move || {
            cn([
                Some(if bordered {
                    "inline-flex h-full items-center border-l border-border/70 px-1 text-foreground/90 transition-colors"
                } else {
                    "inline-flex h-full items-center px-1 text-foreground/90 transition-colors"
                }),
                Some(if limit() {
                    "cursor-not-allowed opacity-64 hover:bg-transparent"
                } else {
                    "hover:bg-accent/70"
                }),
            ])
        }
    };
    let (a, b, c, d) = (
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
    );
    let (da, db, dc, dd) = (
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
        drawer.clone(),
    );
    let groups = computed(move || presentation.with(|p| p.groups.clone()));
    let close_shortcut = labels.close_shortcut.clone();
    view()
        .test_id("thread-terminal-tabs")
        .app_class(tw("flex w-36 min-w-36 flex-col border border-border/70 bg-muted/10"))
        .child(
            view()
                .app_class(tw("flex h-[22px] items-stretch justify-end border-b border-border/70"))
                .child(
                    // Sits above the taller touch resize handle so its buttons keep their taps.
                    view()
                        .app_class(tw("inline-flex h-full items-stretch any-pointer-coarse:relative any-pointer-coarse:z-30"))
                        .child(terminal_action_button(
                            labels.split.clone(),
                            split_class(false),
                            move || !da.can_operate(),
                            move || a.split(false),
                            Icon::SquareSplitHorizontal,
                        ))
                        .child(terminal_action_button(
                            labels.vertical.clone(),
                            split_class(true),
                            move || !db.can_operate(),
                            move || b.split(true),
                            Icon::SquareSplitVertical,
                        ))
                        .child(terminal_action_button(
                            labels.new.clone(),
                            || "inline-flex h-full items-center border-l border-border/70 px-1 text-foreground/90 transition-colors hover:bg-accent/70".into(),
                            move || !dc.can_operate(),
                            move || {
                                if c.can_operate() {
                                    c.launch(Placement::New);
                                }
                            },
                            Icon::Plus,
                        ))
                        .child(terminal_action_button(
                            labels.close.clone(),
                            || "inline-flex h-full items-center border-l border-border/70 px-1 text-foreground/90 transition-colors hover:bg-accent/70".into(),
                            move || !dd.can_operate(),
                            move || {
                                let active = d.presentation.with_untracked(|p| p.active_terminal_id.clone());
                                d.confirm_close(&active);
                            },
                            Icon::Trash2,
                        )),
                ),
        )
        .child(
            scroll().app_class(tw("min-h-0 flex-1 px-1 py-1")).child(each(
                move || groups.get(),
                |group| group.id.clone(),
                move |group, _| {
                    terminal_sidebar_group(drawer.clone(), group, close_shortcut.clone())
                },
            )),
        )
}

/// Port of TerminalSidebarGroup.
fn terminal_sidebar_group(
    drawer: Drawer,
    group: ReadSignal<ResolvedGroup>,
    close_shortcut: Rc<dyn Fn() -> Option<String>>,
) -> impl IntoElement {
    let presentation = drawer.presentation;
    let active = move || presentation.with(|p| p.active_terminal_id.clone());
    let is_group_active = move || group.with(|g| g.terminal_ids.contains(&active()));
    let header_drawer = drawer.clone();
    let show_header = computed(move || presentation.with(|p| p.show_group_headers));
    let rows = computed(move || group.with(|g| g.terminal_ids.clone()));
    view()
        .app_class(tw("pb-0.5"))
        .child(dynamic(move || {
            show_header.get().then(|| {
                let drawer = header_drawer.clone();
                untracked(move || {
                    let target = drawer.clone();
                    nsh_base::button()
                        .accessibility_label(move || Some(SharedString::from(group_label(group.with(ResolvedGroup::kind)))))
                        .on_press(move || {
                            let terminal = group.with_untracked(|g| g.active_terminal(&active()).to_owned());
                            target.activate(&terminal);
                        })
                        .app_class(move || {
                            Some(tw(&cn([
                                Some("flex h-[22px] w-full cursor-pointer items-center gap-1 rounded px-1.5 text-2xs"),
                                Some(if is_group_active() {
                                    "bg-accent/50 text-foreground"
                                } else {
                                    "text-muted-foreground hover:bg-accent/40 hover:text-foreground"
                                }),
                            ])))
                        })
                        .child(dynamic(move || {
                            Some(icon_with_class(
                                match group.with(ResolvedGroup::kind) {
                                    GroupKind::Single => Icon::Square,
                                    GroupKind::Stacked => Icon::SquareSplitVertical,
                                    GroupKind::SideBySide => Icon::SquareSplitHorizontal,
                                },
                                "size-3 shrink-0",
                            ))
                        }))
                        .child(
                            text(move || group_label(group.with(ResolvedGroup::kind)))
                                .app_class(tw("min-w-0 flex-1 truncate text-left")),
                        )
                        .child(
                            text(move || group.with(|g| g.terminal_ids.len()).to_string())
                                .app_class(tw("text-muted-foreground/70 text-3xs tabular-nums")),
                        )
                        .into_element()
                })
            })
        }))
        .child(
            view().app_class(tw("flex flex-col gap-0.5")).child(each(
                move || rows.get(),
                |terminal| terminal.clone(),
                move |terminal, _| {
                    terminal_sidebar_row(drawer.clone(), terminal.get_untracked(), close_shortcut.clone())
                },
            )),
        )
}

fn group_label(kind: GroupKind) -> String {
    match kind {
        GroupKind::Single => t("Single"),
        GroupKind::Stacked => t("Stacked"),
        GroupKind::SideBySide => t("Side by side"),
    }
}

fn terminal_sidebar_row(
    drawer: Drawer,
    terminal: String,
    close_shortcut: Rc<dyn Fn() -> Option<String>>,
) -> impl IntoElement {
    let presentation = drawer.presentation;
    let view_signal = drawer.view;
    let id = terminal.clone();
    let is_active = computed(move || presentation.with(|p| p.active_terminal_id == id));
    let id = terminal.clone();
    let label = computed(move || view_signal.with(|view| terminal_label_text(&view.label(&id))));
    let can_operate = computed(move || view_signal.with(|view| view.can_operate));
    let (close_drawer, select_drawer) = (drawer.clone(), drawer);
    let close_id = terminal.clone();
    view()
        .app_class(move || {
            Some(tw(&cn([
                Some(
                    "group/tab flex h-6 w-full items-center gap-0.5 rounded-md pr-2 pl-1.5 text-xs",
                ),
                Some(if is_active.get() {
                    "bg-accent text-foreground"
                } else {
                    "text-muted-foreground hover:bg-accent/60 hover:text-foreground"
                }),
            ])))
        })
        .child(dynamic(move || {
            let glyph = icon_with_class(Icon::SquareTerminal, "size-3 shrink-0").into_element();
            if !can_operate.get() {
                return glyph;
            }
            let shortcut = is_active.get().then(|| close_shortcut()).flatten();
            let close_label = close_tab_label(&label.get(), shortcut.as_deref());
            let (drawer, terminal) = (close_drawer.clone(), close_id.clone());
            untracked(move || {
                panel_tab_close_button(
                    glyph,
                    close_label.clone(),
                    move || drawer.confirm_close(&terminal),
                    Some(close_label),
                )
                .into_element()
            })
        }))
        .child(
            nsh_base::button()
                .accessibility_label(move || Some(SharedString::from(label.get())))
                .on_press(move || select_drawer.activate(&terminal))
                .app_class(tw(
                    "flex min-w-0 flex-1 cursor-pointer items-center gap-1 text-left",
                ))
                .child(text(move || label.get()).app_class(tw("truncate"))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_the_web_copy() {
        assert_eq!(
            terminal_label_text(&TerminalLabel::Numbered("3".into())),
            "Terminal 3"
        );
        assert_eq!(
            terminal_label_text(&TerminalLabel::Text("dev".into())),
            "dev"
        );
        assert_eq!(
            split_label(ActionLabel::Limit(4), false),
            "Split Terminal Horizontally (max 4 per group)"
        );
        assert_eq!(
            split_label(ActionLabel::Shortcut("Ctrl+Shift+D".into()), true),
            "Split Terminal Vertically (Ctrl+Shift+D)"
        );
        assert_eq!(new_label(ActionLabel::Plain), "New Terminal");
        assert_eq!(
            close_tab_label("Terminal 1", Some("Ctrl+W")),
            "Close Terminal 1 (Ctrl+W)"
        );
        assert_eq!(
            close_confirmation_message(&CloseConfirmation::One("Terminal 2".into())),
            "Close terminal \"Terminal 2\"?\nThis stops the running process and clears its history."
        );
        assert_eq!(
            close_confirmation_message(&CloseConfirmation::Many(vec!["a".into(), "b".into()])),
            "Close 2 terminals?\nThis stops their running processes and clears their histories: \"a\", \"b\"."
        );
    }
}
