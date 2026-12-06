//! Shared composer permission controls, as used by the context strip and footer overflow.

use std::rc::Rc;

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    services::settings::models::{runtime_mode_description, runtime_mode_label},
    thread_views::composer::model_service::{ComposerModelsSession, ComposerPermissions},
};
use t3_contracts::provider_policy::RuntimeMode;

use crate::{
    i18n::{Text, Value, t, tr},
    keys::bindings::{Keybindings, Scope},
    runtime::{Rt, tasks::watch},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        menu::{
            ItemOptions, MenuOptions, menu, menu_horizontal_radio_group, menu_popup_with,
            menu_radio_item,
        },
        toast::{self, ToastOptions},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

pub(crate) fn compact_footer(width: f32, wide_actions: bool) -> bool {
    width > 0.0 && width < if wide_actions { 780.0 } else { 620.0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ModePlacement {
    Label,
    Icon,
    Overflow,
}

fn fit_mode(
    host: f32,
    model: f32,
    labelled: f32,
    icon: f32,
    prior: ModePlacement,
) -> ModePlacement {
    let remaining = host - model - 4.0;
    for (placement, width) in [
        (ModePlacement::Label, labelled),
        (ModePlacement::Icon, icon),
    ] {
        let slack = if placement < prior { 1.0 } else { 0.0 };
        if width <= remaining - slack {
            return placement;
        }
    }
    ModePlacement::Overflow
}

#[derive(Clone)]
pub(crate) struct ComposerPermissionsControl {
    modes: Memo<Option<ComposerPermissions>>,
    disabled: Memo<bool>,
    choose: Rc<dyn Fn(RuntimeMode)>,
}

impl ComposerPermissionsControl {
    pub(crate) fn new<P: Platform + Clone + 'static>(
        models: ComposerModelsSession<P>,
        draft_id: Option<String>,
        disabled: Memo<bool>,
        focus: impl Fn() + 'static,
    ) -> Self {
        let modes = signal(models.permissions(draft_id.as_deref()));
        let mut changes = models.changes();
        let watching = models.clone();
        let current = draft_id.clone();
        watch(async move {
            while changes.next().await.is_some() {
                modes.set(watching.permissions(current.as_deref()));
            }
        });
        Self {
            modes: computed(move || modes.get()),
            disabled,
            choose: Rc::new(move |mode| {
                if disabled.get_untracked() {
                    return;
                }
                match models.set_permissions(draft_id.as_deref(), mode) {
                    Ok(()) => focus(),
                    Err(error) => {
                        toast::toast_manager().add(toast::stacked_thread_toast(ToastOptions {
                            variant: toast::Variant::Error,
                            title: "Could not update permissions".into(),
                            description: Some(Text::content(error.to_string())),
                            ..Default::default()
                        }));
                    }
                }
            }),
        }
    }

    fn show_mode(&self) -> bool {
        self.modes.with(|view| {
            view.as_ref()
                .is_some_and(|view| view.selected != view.default)
        })
    }

    pub(crate) fn fit(
        &self,
        host: Signal<f32>,
        model_width: Memo<f32>,
        resting: Memo<bool>,
    ) -> (Memo<bool>, Memo<bool>) {
        let placement = signal(ModePlacement::Label);
        let modes = self.modes;
        let measure = nsh_core::element::text_measurer();
        effect(move || {
            let host = host.get();
            let model_width = model_width.get();
            let resting = resting.get();
            let mode = modes.with(|modes| modes.as_ref().map(|modes| modes.selected));
            let Some(mode) = mode.filter(|_| host > 0.0) else {
                return;
            };
            let icon = if resting { 24.0 } else { 28.0 };
            let label = if resting {
                icon
            } else {
                icon + 4.0 + measure("500 14px Inter", &t(runtime_mode_label(&mode))).0
            };
            placement.set(fit_mode(
                host,
                model_width,
                label,
                icon,
                placement.get_untracked(),
            ));
        });
        (
            computed(move || placement.get() == ModePlacement::Overflow),
            computed(move || resting.get() || placement.get() == ModePlacement::Icon),
        )
    }

    pub(crate) fn footer(
        self,
        compact: Memo<bool>,
        icon_only: Memo<bool>,
        picker: Option<super::model_picker::PickerHandle>,
    ) -> impl IntoElement {
        let open = signal(false);
        let keys = use_context::<Keybindings>();
        let control = self.clone();
        if let Some(keys) = keys {
            let disabled = control.disabled;
            let visible = control.clone();
            keys.register(Scope::default().command("composer.mode", move |event| {
                if disabled.get() {
                    return false;
                }
                if visible.show_mode() {
                    open.set(true);
                } else if let Some(picker) = picker {
                    picker.set_open(true);
                } else {
                    return false;
                }
                event.claim();
                true
            }));
        }
        // The popup belongs to the visible trigger and is dismissed when the layout changes.
        effect(move || {
            compact.get();
            if !control.show_mode() || open.get_untracked() {
                open.set(false);
            }
        });
        dynamic(move || {
            self.show_mode().then(|| {
                let compact = compact.get();
                let control = self.clone();
                untracked(|| control.popup(compact, icon_only, false, open))
            })
        })
    }

    pub(crate) fn picker_footer(self) -> AnyElement {
        dynamic(move || {
            let modes = self.modes.get()?;
            let control = self.clone();
            Some(untracked(|| control.section(modes, false).into_element()))
        })
        .into_element()
    }

    fn context_chip(self) -> impl IntoElement {
        let open = signal(false);
        if let Some(keys) = use_context::<Keybindings>() {
            let ready = self.modes;
            let disabled = self.disabled;
            keys.register(Scope::default().command("composer.mode", move |event| {
                if disabled.get() || !ready.with(Option::is_some) {
                    return false;
                }
                event.claim();
                open.set(true);
                true
            }));
        }
        dynamic(move || {
            self.modes.with(Option::is_some).then(|| {
                let control = self.clone();
                untracked(|| control.popup(false, computed(|| false), true, open))
            })
        })
    }

    fn popup(
        self,
        compact: bool,
        icon_only: Memo<bool>,
        context_chip: bool,
        open: Signal<bool>,
    ) -> AnyElement {
        let current = computed(move || {
            self.modes.with(|view| {
                view.as_ref()
                    .map_or(RuntimeMode::ApprovalRequired, |view| view.selected)
            })
        });
        let trigger = nsh_base::button()
            .accessibility_label(move || Some(if compact {
                t("More composer controls").into()
            } else {
                tr("Permissions: {mode}", &[("mode", Value::Text(t(runtime_mode_label(&current.get()))))]).into()
            }))
            .disabled(self.disabled)
            .app_class(tw(if context_chip {
                "ms-auto flex h-6 min-w-0 shrink-0 items-center gap-1 rounded-md px-1.5 text-xs text-muted-foreground hover:bg-accent focus-visible:ring-2"
            } else {
                "flex h-7 min-w-0 shrink-0 items-center gap-1 rounded-md px-1.5 text-sm text-foreground hover:bg-accent focus-visible:ring-2"
            }))
            .child(dynamic(move || icon_with_class(
                if compact { Icon::Ellipsis } else { permission_icon(current.get()) },
                if context_chip { "size-3" } else { "size-4" },
            )))
            .child(when(move || !compact && !icon_only.get(), move || {
                text(move || t(runtime_mode_label(&current.get())))
                    .app_class(tw("truncate"))
            }));
        let keys = use_context::<Keybindings>();
        let control = menu(
            trigger,
            MenuOptions {
                open: Some(open),
                side: Placement::Top,
                align: if context_chip {
                    Align::End
                } else {
                    Align::Start
                },
                ..Default::default()
            },
            menu_popup_with(move || {
                let modes = self.modes.get();
                modes.map_or_else(|| view().into_element(), |modes| self.section(modes, true))
            }),
        );
        if compact {
            return control.into_element();
        }
        view()
            .app_class(tw("inline-flex shrink-0"))
            .tooltip(tooltip(
                tooltip_create_handle(),
                TooltipOptions::default(),
                text(move || {
                    if context_chip {
                        return keys
                            .and_then(|keys| keys.shortcut_label("composer.mode"))
                            .map_or_else(
                                || t("Permissions"),
                                |shortcut| {
                                    tr(
                                        "Permissions · {shortcut}",
                                        &[("shortcut", Value::Text(shortcut))],
                                    )
                                },
                            );
                    }
                    let mode = current.get();
                    tr(
                        "Permissions: {mode}. {description}",
                        &[
                            ("mode", Value::Text(t(runtime_mode_label(&mode)))),
                            (
                                "description",
                                Value::Text(t(runtime_mode_description(&mode))),
                            ),
                        ],
                    )
                }),
            ))
            .child(control)
            .into_element()
    }

    fn section(&self, modes: ComposerPermissions, in_menu: bool) -> AnyElement {
        let mut buttons =
            view().app_class(tw("flex flex-row gap-0.5 rounded-lg bg-input/40 p-0.5"));
        let hovered = signal(None::<RuntimeMode>);
        let modes = stored(modes);
        let active = modes.with(|modes| modes.selected);
        let choose = self.choose.clone();
        for (mode, denial) in modes.with(|modes| modes.options.clone()) {
            let label = t(runtime_mode_label(&mode));
            let hint = denial
                .clone()
                .unwrap_or_else(|| t(runtime_mode_description(&mode)));
            let switch = choose.clone();
            let disabled = self.disabled;
            let choice = if in_menu {
                menu_radio_item(
                    label.clone(),
                    label,
                    ItemOptions {
                        disabled: Prop::bind(move || disabled.get() || denial.is_some()),
                        ..Default::default()
                    },
                    icon_with_class(permission_icon(mode), "size-3.5"),
                    move || switch(mode),
                )
                .into_element()
            } else {
                nsh_base::button()
                    .accessibility_label(Some(label.into()))
                    .disabled(move || disabled.get() || denial.is_some())
                    .app_class(tw(if active == mode {
                        "flex h-6 grow items-center justify-center rounded-md bg-accent p-1"
                    } else {
                        "flex h-6 grow items-center justify-center rounded-md p-1 hover:bg-accent"
                    }))
                    .on_press(move || switch(mode))
                    .child(icon_with_class(permission_icon(mode), "size-3.5"))
                    .into_element()
            };
            let focus = element_ref();
            focus.on_focus_in(move || hovered.set(Some(mode)));
            focus.on_focus_out(move || hovered.set(None));
            buttons = buttons.child(
                view()
                    .element_ref(&focus)
                    .app_class(tw("min-w-0 flex-1"))
                    .on_mouse_enter(move |_: &MouseEvent| hovered.set(Some(mode)))
                    .on_mouse_leave(move |_: &MouseEvent| hovered.set(None))
                    .tooltip(tooltip(
                        tooltip_create_handle(),
                        TooltipOptions::default(),
                        text(hint),
                    ))
                    .child(choice),
            );
        }
        let label = move || t(runtime_mode_label(&active));
        let description = move || {
            let mode = hovered.get().unwrap_or(active);
            modes.with(|modes| {
                modes
                    .options
                    .iter()
                    .find(|(choice, _)| *choice == mode)
                    .and_then(|(_, denial)| denial.clone())
                    .unwrap_or_else(|| t(runtime_mode_description(&mode)))
            })
        };
        view()
            .app_class(tw("flex w-72 max-w-full flex-col gap-1.5 px-2 py-1.5"))
            .child(
                text(t("Permissions")).app_class(tw("text-xs font-medium text-muted-foreground")),
            )
            .child(if in_menu {
                menu_horizontal_radio_group(t("Permissions"), label, buttons).into_element()
            } else {
                buttons.into_element()
            })
            .child(
                text(move || t(runtime_mode_label(&hovered.get().unwrap_or(active))))
                    .app_class(tw("text-sm text-foreground")),
            )
            .child(text(description).app_class(tw("min-h-8 text-xs text-muted-foreground")))
            .into_element()
    }
}

fn permission_icon(mode: RuntimeMode) -> Icon {
    match mode {
        RuntimeMode::ApprovalRequired => Icon::Lock,
        RuntimeMode::AutoAcceptEdits => Icon::PenLine,
        RuntimeMode::Auto => Icon::ShieldCheck,
        RuntimeMode::FullAccess => Icon::ShieldOff,
    }
}

pub(crate) fn draft_context_permissions(
    draft_id: &str,
    disabled: Memo<bool>,
    focus: impl Fn() + 'static,
) -> AnyElement {
    let Some(client) = use_context::<Rt>().and_then(|rt| rt.backend().client()) else {
        return view().into_element();
    };
    draft_context_permissions_for(&client, draft_id, disabled, focus)
}

fn draft_context_permissions_for<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    draft_id: &str,
    disabled: Memo<bool>,
    focus: impl Fn() + 'static,
) -> AnyElement {
    let navigation = client.new_threads();
    let id = draft_id.to_owned();
    let current = signal(navigation.draft_key(&id));
    let mut changes = client.composer_drafts().changes();
    let watched_id = id.clone();
    watch(async move {
        while changes.next().await.is_some() {
            current.set(navigation.draft_key(&watched_id));
        }
    });
    let client = client.clone();
    let focus = Rc::new(focus);
    dynamic(move || {
        let key = current.get()?;
        let focus = focus.clone();
        Some(untracked(|| {
            ComposerPermissionsControl::new(
                client.composer_models(&key),
                Some(id.clone()),
                disabled,
                move || focus(),
            )
            .context_chip()
            .into_element()
        }))
    })
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_engine::{EngineConfig, Root};
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_testing::Headless;

    #[cfg(not(target_arch = "wasm32"))]
    #[derive(Clone, PartialEq, Props)]
    struct FixtureProps {
        width: f32,
        context: bool,
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[component]
    fn PermissionControls(props: FixtureProps) -> impl IntoElement {
        crate::theme::install(&crate::theme::ThemeChoice::default());
        let current = signal(RuntimeMode::Auto);
        let modes = computed(move || {
            Some(ComposerPermissions {
                requested: current.get(),
                requested_denial: None,
                selected: current.get(),
                default: RuntimeMode::ApprovalRequired,
                options: vec![
                    (RuntimeMode::ApprovalRequired, None),
                    (RuntimeMode::Auto, None),
                    (RuntimeMode::FullAccess, Some("Managed policy".into())),
                ],
            })
        });
        let control = ComposerPermissionsControl {
            modes,
            disabled: computed(|| false),
            choose: Rc::new(move |mode| current.set(mode)),
        };
        let host = signal(0.0);
        let permissions = if props.context {
            control.context_chip().into_element()
        } else {
            let (overflow, icon_only) = control.fit(host, computed(|| 160.0), computed(|| false));
            control.footer(overflow, icon_only, None).into_element()
        };
        view()
            .app_class(tw("flex items-start p-4"))
            .child(
                view()
                    .w(px(props.width))
                    .on_layout(move |bounds: &Bounds<Points>| {
                        host.set(bounds.size.width.0);
                    })
                    .child(permissions),
            )
            .child(text(move || t(runtime_mode_label(&current.get()))))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn measured_footer_overflow_chooses_permissions() {
        for (width, compact) in [(191.0, true), (193.0, false), (300.0, false)] {
            let mut app = Headless::start(EngineConfig {
                ui_sets: crate::registries(),
                ..EngineConfig::new(Root::new::<PermissionControls>(move || FixtureProps {
                    width,
                    context: false,
                }))
            })
            .unwrap();
            let overflow = "role:button[More composer controls]";
            if compact {
                app.wait_for(overflow).unwrap();
                app.press(overflow).unwrap();
                app.wait_for("role:menuitemradio[Full access]").unwrap();
                let _ = app.press("role:menuitemradio[Full access]");
                assert!(app.screen().shows("Auto"));
                app.press("role:menuitemradio[Supervised]").unwrap();
                app.wait_for("Supervised").unwrap();
                assert!(!app.screen().matches(overflow).unwrap());
            } else {
                app.wait_for("role:button[Permissions: Auto]").unwrap();
                app.settle();
                assert!(!app.screen().matches(overflow).unwrap());
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn draft_permissions_chip_remains_available_when_the_mode_returns_to_default() {
        let mut app = Headless::start(EngineConfig {
            ui_sets: crate::registries(),
            ..EngineConfig::new(Root::new::<PermissionControls>(|| FixtureProps {
                width: 600.0,
                context: true,
            }))
        })
        .unwrap();
        app.wait_for("role:button[Permissions: Auto]").unwrap();
        app.press("role:button[Permissions: Auto]").unwrap();
        app.press("role:menuitemradio[Supervised]").unwrap();
        app.wait_for("role:button[Permissions: Supervised]")
            .unwrap();
    }

    #[test]
    fn mode_uses_an_icon_before_overflow_and_restores_its_label_when_space_returns() {
        assert_eq!(
            fit_mode(202.0, 160.0, 80.0, 28.0, ModePlacement::Label),
            ModePlacement::Icon
        );
        assert_eq!(
            fit_mode(191.0, 160.0, 80.0, 28.0, ModePlacement::Icon),
            ModePlacement::Overflow
        );
        assert_eq!(
            fit_mode(192.0, 160.0, 80.0, 28.0, ModePlacement::Overflow),
            ModePlacement::Overflow
        );
        assert_eq!(
            fit_mode(193.0, 160.0, 80.0, 28.0, ModePlacement::Overflow),
            ModePlacement::Icon
        );
        assert_eq!(
            fit_mode(245.0, 160.0, 80.0, 28.0, ModePlacement::Icon),
            ModePlacement::Label
        );
    }
}
