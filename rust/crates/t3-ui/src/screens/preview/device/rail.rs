//! The buttons beside the mirror. Port of `DeviceControlsRail.tsx`.

use super::{
    Panel,
    controls::{self, Controls},
    mirror::Mirror,
};
use crate::{
    i18n::{Value, t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::{Icon, icon_with_class},
        menu::{
            ItemOptions, MenuOptions, Variant as MenuVariant, menu_button, menu_item, menu_popup,
            menu_radio_group, menu_radio_item, menu_separator,
        },
    },
};
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{
    device_stream::{DeviceInput, HardwareButton},
    platform::Platform,
    preview::device::{DeviceAccess, actions::DeviceActionBody},
};
use t3_contracts::device::{
    DeviceAppearance, DeviceHostKind, DeviceOrientation, DevicePlatform, DeviceSummary,
    DeviceTextSize,
};

/// Everything the rail acts on.
pub(super) struct Rail<P: Platform + Clone + 'static> {
    pub panel: Panel<P>,
    pub access: DeviceAccess,
    pub device: DeviceSummary,
    pub host_kind: Option<DeviceHostKind>,
    pub mirror: Mirror,
    pub controls: Controls,
    pub tools_open: Signal<bool>,
    pub screenshot_pending: Signal<bool>,
    pub on_screenshot: Rc<dyn Fn()>,
    pub on_close: Rc<dyn Fn()>,
    pub on_power_off: Rc<dyn Fn()>,
    /// Added to the end of the rail: fold and Duo controls.
    pub folding: Option<AnyElement>,
}

fn rail_button(
    label: String,
    icon: Icon,
    pressed: bool,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Icon { icon, label },
        if pressed {
            ButtonVariant::Secondary
        } else {
            ButtonVariant::Ghost
        },
        ButtonSize::IconSm,
        disabled,
        press,
    )
    .into_element()
}

fn divider() -> AnyElement {
    view()
        .app_class(tw("my-1 h-px w-5 shrink-0 bg-border/70"))
        .into_element()
}

pub(super) fn rail<P: Platform + Clone + 'static>(rail: Rail<P>) -> impl IntoElement {
    let Rail {
        panel,
        access,
        device,
        host_kind,
        mirror,
        controls,
        tools_open,
        screenshot_pending,
        on_screenshot,
        on_close,
        on_power_off,
        folding,
    } = rail;
    let runs_host_commands = matches!(host_kind, Some(DeviceHostKind::Local | DeviceHostKind::Ssh));
    let simlock = host_kind == Some(DeviceHostKind::Simlock);
    let android = device.platform == DevicePlatform::Android;
    let can_operate = access.can_operate;
    let input_disabled = move || !can_operate || !mirror.input_connected();
    let press = move |button: HardwareButton| {
        move || {
            let _ = mirror.send(DeviceInput::Button(button));
        }
    };
    let act = {
        let (access, device) = (access.clone(), device.clone());
        move |body: DeviceActionBody| {
            controls::act(
                panel,
                controls,
                access.clone(),
                device.clone(),
                body,
                |_| {},
            )
        }
    };
    let settings_appearance = move || {
        controls.detail.with(|detail| {
            detail
                .as_ref()
                .and_then(|d| d.settings.appearance.clone().flatten())
        })
    };
    let settings_text_size = move || {
        controls.detail.with(|detail| {
            detail
                .as_ref()
                .and_then(|d| d.settings.text_size.clone().flatten())
        })
    };

    let mut pill = view()
        .app_class(tw(
            "pointer-events-auto flex shrink-0 flex-col items-center gap-1 rounded-full border border-border/50 bg-background/80 p-2 shadow-sm",
        ))
        .child(rail_button(
            t("Home"),
            Icon::House,
            false,
            input_disabled,
            press(HardwareButton::Home),
        ));
    if android {
        pill = pill
            .child(rail_button(
                t("Back"),
                Icon::ChevronLeft,
                false,
                input_disabled,
                press(HardwareButton::Back),
            ))
            .child(rail_button(
                t("Recents"),
                Icon::Square,
                false,
                input_disabled,
                press(HardwareButton::Recents),
            ));
        if runs_host_commands {
            let act = act.clone();
            pill = pill.child(menu_button(
                t("Rotate device"),
                move || controls.disabled() || !can_operate,
                icon_with_class(Icon::RotateCcw, "size-4"),
                MenuOptions {
                    side: Placement::Left,
                    ..Default::default()
                },
                menu_popup(
                    view()
                        .child(menu_item(
                            t("Portrait"),
                            ItemOptions::default(),
                            text(t("Portrait")),
                            {
                                let act = act.clone();
                                move || {
                                    act(DeviceActionBody::SetOrientation(
                                        DeviceOrientation::Portrait,
                                    ))
                                }
                            },
                        ))
                        .child(menu_item(
                            t("Landscape"),
                            ItemOptions::default(),
                            text(t("Landscape")),
                            move || {
                                act(DeviceActionBody::SetOrientation(
                                    DeviceOrientation::LandscapeLeft,
                                ))
                            },
                        )),
                ),
            ));
        }
    } else if !simlock {
        pill = pill.child(rail_button(
            t("Rotate device"),
            Icon::RotateCcw,
            false,
            input_disabled,
            move || {
                let _ = mirror.send(DeviceInput::Rotate);
            },
        ));
    }
    if runs_host_commands {
        let next = move || match settings_appearance() {
            Some(DeviceAppearance::Dark) => DeviceAppearance::Light,
            _ => DeviceAppearance::Dark,
        };
        let appearance_label = move || {
            tr(
                "Switch device to {mode} mode",
                &[(
                    "mode",
                    Value::Text(
                        match next() {
                            DeviceAppearance::Light => "light",
                            DeviceAppearance::Dark => "dark",
                        }
                        .into(),
                    ),
                )],
            )
        };
        pill = pill.child(divider()).child(dynamic({
            let act = act.clone();
            move || {
                let act = act.clone();
                let dark = settings_appearance() == Some(DeviceAppearance::Dark);
                rail_button(
                    appearance_label(),
                    if dark { Icon::Sun } else { Icon::Moon },
                    false,
                    move || controls.disabled() || !can_operate || settings_appearance().is_none(),
                    move || act(DeviceActionBody::SetAppearance(next())),
                )
            }
        }));
        let act_size = act.clone();
        pill = pill
            .child(menu_button(
                t("Device text size"),
                move || controls.disabled() || !can_operate || settings_text_size().is_none(),
                icon_with_class(Icon::Type, "size-4"),
                MenuOptions {
                    side: Placement::Left,
                    ..Default::default()
                },
                menu_popup(menu_radio_group(
                    t("Device text size"),
                    move || {
                        settings_text_size()
                            .map(|size| text_size_value(&size).to_owned())
                            .unwrap_or_default()
                    },
                    view().children(TEXT_SIZES.iter().map(|(value, label)| {
                        let act = act_size.clone();
                        let size = value.clone();
                        menu_radio_item(
                            t(label),
                            text_size_value(value).to_owned(),
                            ItemOptions::default(),
                            text(t(label)),
                            move || act(DeviceActionBody::SetTextSize(size.clone())),
                        )
                        .into_element()
                    })),
                    |_| {},
                )),
            ))
            .child(dynamic(move || {
                rail_button(
                    t("Device tools"),
                    Icon::SlidersHorizontal,
                    tools_open.get(),
                    || false,
                    move || tools_open.update(|open| *open = !*open),
                )
            }));
    }
    if !simlock {
        pill = pill.child(dynamic(move || {
            let pending = screenshot_pending.get();
            let capture = on_screenshot.clone();
            rail_button(
                t(if pending {
                    "Capturing screenshot"
                } else {
                    "Save screenshot"
                }),
                Icon::Camera,
                false,
                move || !mirror.streaming() || screenshot_pending.get(),
                move || capture(),
            )
        }));
    }
    let (close, power_off) = (on_close, on_power_off);
    pill = pill
        .child(menu_button(
            t("More device actions"),
            || false,
            icon_with_class(Icon::Ellipsis, "size-4"),
            MenuOptions {
                side: Placement::Left,
                align: Align::End,
                ..Default::default()
            },
            menu_popup(
                view()
                    .child(menu_item(
                        t("Close device panel"),
                        ItemOptions::default(),
                        text(t("Close device panel")),
                        move || close(),
                    ))
                    .child(menu_separator())
                    .child(menu_item(
                        t(if simlock {
                            "Return device to the pool"
                        } else {
                            "Power off device"
                        }),
                        ItemOptions {
                            variant: MenuVariant::Destructive,
                            disabled: Prop::bind(move || {
                                !can_operate || panel.pending.with(Option::is_some)
                            }),
                            ..Default::default()
                        },
                        text(t(if simlock {
                            "Return device to the pool"
                        } else {
                            "Power off device"
                        })),
                        move || power_off(),
                    )),
            ),
        ))
        .child(divider())
        // The 3D phone needs a renderer this client does not have; the flat view is the only view.
        .child(rail_button(t("3D view"), Icon::Box, false, || true, || {}))
        .child(rail_button(
            t("Flat view"),
            Icon::Smartphone,
            true,
            move || !mirror.streaming(),
            || {},
        ));
    // Unlike the browser's rail this one does not scroll: `overflow-y-auto` has no NSH class.
    view()
        .role(AccessibilityRole::Toolbar)
        .label(t("Device controls"))
        .test_id("device-controls")
        .app_class(tw(
            "pointer-events-none absolute inset-y-0 right-0 z-10 flex w-14 flex-col items-center justify-center gap-2 py-3 pr-2",
        ))
        .child(pill)
        .child(folding)
}

const TEXT_SIZES: [(DeviceTextSize, &str); 4] = [
    (DeviceTextSize::Small, "Small"),
    (DeviceTextSize::Default, "Default"),
    (DeviceTextSize::Large, "Large"),
    (DeviceTextSize::ExtraLarge, "Extra large"),
];

fn text_size_value(size: &DeviceTextSize) -> &'static str {
    match size {
        DeviceTextSize::Small => "small",
        DeviceTextSize::Default => "default",
        DeviceTextSize::Large => "large",
        DeviceTextSize::ExtraLarge => "extra-large",
    }
}
