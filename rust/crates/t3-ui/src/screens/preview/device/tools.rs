//! The device's tools beside the mirror. Port of `DeviceToolsPanel.tsx`.
//!
//! The iOS event log is not part of this port: it streams from serve-sim, which only runs on a
//! Mac (Apple testing comes last). Select menus are menus with radio items, the control this
//! client already uses for the rail's choices.

use super::{
    Panel,
    controls::{self, Controls},
};
use crate::{
    i18n::t,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::{Icon, icon_with_class},
        input::{InputSize, text_field_with},
        menu::{MenuOptions, menu_button, menu_popup, menu_radio_group, menu_radio_item},
        scroll_area::scroll_area,
        skeleton::{SpinnerSize, Tone, spinner},
        switch::{ControlState, Size as SwitchSize, switch},
        toggle::{Content, GroupItem, GroupOptions, toggle_group},
    },
};
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{
    platform::Platform,
    preview::device::{DeviceAccess, actions::DeviceActionBody},
};
use t3_contracts::device::{
    DeviceAppearance, DeviceColorFilter, DeviceLiquidGlass, DeviceOrientation, DevicePermission,
    DevicePermissionDecision, DevicePlatform, DeviceSettings, DeviceSummary, DeviceTextSize,
    DeviceToggleSetting,
};

const TEXT_SIZES: [(DeviceTextSize, &str); 4] = [
    (DeviceTextSize::Small, "Small"),
    (DeviceTextSize::Default, "Default"),
    (DeviceTextSize::Large, "Large"),
    (DeviceTextSize::ExtraLarge, "Extra large"),
];

const COLOR_FILTERS: [(DeviceColorFilter, &str); 5] = [
    (DeviceColorFilter::None, "None"),
    (DeviceColorFilter::Grayscale, "Grayscale"),
    (DeviceColorFilter::RedGreen, "Red / green (protanopia)"),
    (DeviceColorFilter::GreenRed, "Green / red (deuteranopia)"),
    (DeviceColorFilter::BlueYellow, "Blue / yellow (tritanopia)"),
];

const ORIENTATIONS: [(DeviceOrientation, &str); 4] = [
    (DeviceOrientation::Portrait, "Portrait"),
    (DeviceOrientation::LandscapeLeft, "Landscape left"),
    (DeviceOrientation::PortraitUpsideDown, "Upside down"),
    (DeviceOrientation::LandscapeRight, "Landscape right"),
];

const IOS_PERMISSIONS: [(DevicePermission, &str); 11] = [
    (DevicePermission::Camera, "Camera"),
    (DevicePermission::Microphone, "Microphone"),
    (DevicePermission::Photos, "Photos"),
    (DevicePermission::Contacts, "Contacts"),
    (DevicePermission::Calendar, "Calendar"),
    (DevicePermission::Reminders, "Reminders"),
    (DevicePermission::Location, "Location"),
    (DevicePermission::Notifications, "Notifications"),
    (DevicePermission::Motion, "Motion"),
    (DevicePermission::MediaLibrary, "Media library"),
    (DevicePermission::Faceid, "Face ID"),
];

const ANDROID_PERMISSIONS: [(DevicePermission, &str); 8] = [
    (DevicePermission::Camera, "Camera"),
    (DevicePermission::Microphone, "Microphone"),
    (DevicePermission::Photos, "Photos"),
    (DevicePermission::Contacts, "Contacts"),
    (DevicePermission::Calendar, "Calendar"),
    (DevicePermission::Location, "Location"),
    (DevicePermission::Notifications, "Notifications"),
    (DevicePermission::Motion, "Physical activity"),
];

const LOCATION_PRESETS: [(&str, f64, f64); 5] = [
    ("San Francisco", 37.7749, -122.4194),
    ("New York", 40.7128, -74.006),
    ("London", 51.5074, -0.1278),
    ("Stockholm", 59.3293, 18.0686),
    ("Tokyo", 35.6762, 139.6503),
];

/// Everything the panel acts on.
pub(super) struct Tools<P: Platform + Clone + 'static> {
    pub panel: Panel<P>,
    pub access: DeviceAccess,
    pub device: DeviceSummary,
    pub controls: Controls,
    pub host_diagnostics: Option<String>,
    pub ax_overlay: Signal<bool>,
    /// Whether the mirror holds a hub ticket the overlay can read with.
    pub hub_ready: Rc<dyn Fn() -> bool>,
    pub on_close: Rc<dyn Fn()>,
}

/// Sends `body` through the device's controls; `done` hears whether the host took it.
type Act = Rc<dyn Fn(DeviceActionBody, Box<dyn FnOnce(bool)>)>;

fn section(title: &str, children: impl IntoElement) -> AnyElement {
    view()
        .role(AccessibilityRole::Group)
        .label(t(title))
        .app_class(tw("flex flex-col gap-2 border-b px-3 py-2.5"))
        .child(text(t(title)).app_class(tw("text-xs font-medium text-muted-foreground")))
        .child(children)
        .into_element()
}

fn row(label: &str, control: impl IntoElement) -> AnyElement {
    view()
        .app_class(tw("flex min-h-7 items-center justify-between gap-3"))
        .child(text(t(label)).app_class(tw("shrink-0 text-xs text-muted-foreground")))
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center justify-end"))
                .child(control),
        )
        .into_element()
}

fn switch_row(
    label: &'static str,
    checked: impl Fn() -> Option<bool> + Copy + 'static,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(bool) + 'static,
) -> AnyElement {
    row(
        label,
        switch(
            t(label),
            ControlState {
                checked: Prop::bind(move || checked().unwrap_or(false)),
                // A setting the host did not report cannot be changed.
                disabled: Prop::bind(move || disabled() || checked().is_none()),
                ..Default::default()
            },
            SwitchSize::Sm,
            change,
        ),
    )
}

fn small_button(
    label: &str,
    variant: ButtonVariant,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(t(label)),
        variant,
        ButtonSize::Xs,
        disabled,
        press,
    )
    .into_element()
}

/// `ChoiceSelect`: the current choice, or the placeholder, opening the list of choices.
fn choice<V: Clone + PartialEq + 'static>(
    label: &'static str,
    value: impl Fn() -> Option<V> + Copy + 'static,
    options: &'static [(V, &'static str)],
    placeholder: &'static str,
    disabled: impl Fn() -> bool + 'static,
    change: impl Fn(V) + 'static,
) -> AnyElement {
    let change = Rc::new(change);
    let current =
        move || value().and_then(|value| options.iter().position(|(option, _)| *option == value));
    menu_button(
        t(label),
        disabled,
        view()
            .app_class(tw(
                "flex h-6 w-40 items-center gap-1 rounded-md border border-input px-2 text-xs",
            ))
            .child(dynamic(move || match current() {
                Some(index) => text(t(options[index].1))
                    .app_class(tw("min-w-0 flex-1 truncate text-left"))
                    .into_element(),
                None => text(t(placeholder))
                    .app_class(tw(
                        "min-w-0 flex-1 truncate text-left text-muted-foreground",
                    ))
                    .into_element(),
            }))
            .child(icon_with_class(Icon::ChevronDown, "size-3.5 opacity-70")),
        MenuOptions {
            side: Placement::Bottom,
            align: Align::End,
            ..Default::default()
        },
        menu_popup(menu_radio_group(
            t(label),
            move || current().map(|index| index.to_string()).unwrap_or_default(),
            view().children(options.iter().enumerate().map(|(index, (option, name))| {
                let change = change.clone();
                let option = option.clone();
                menu_radio_item(
                    t(name),
                    index.to_string(),
                    Default::default(),
                    text(t(name)),
                    move || {
                        // Choosing the current value sends nothing.
                        if value().as_ref() != Some(&option) {
                            change(option.clone());
                        }
                    },
                )
                .into_element()
            })),
            |_| {},
        )),
    )
    .into_element()
}

/// `SubmitRow`: a field and a button; the field clears once the host took the value.
fn submit_row(
    placeholder: &str,
    action: &'static str,
    disabled: impl Fn() -> bool + Copy + 'static,
    submit: impl Fn(String, Box<dyn FnOnce(bool)>) + 'static,
) -> AnyElement {
    let value = signal(String::new());
    let submit = Rc::new(move || {
        let trimmed = value.get_untracked().trim().to_owned();
        if trimmed.is_empty() || disabled() {
            return;
        }
        submit(
            trimmed,
            Box::new(move |sent| {
                if sent {
                    let _ = value.try_set(String::new());
                }
            }),
        );
    });
    let on_enter = submit.clone();
    view()
        .app_class(tw("flex gap-1.5"))
        .child(
            view()
                .app_class(tw("min-w-0 flex-1"))
                .child(text_field_with(
                    value,
                    t(placeholder),
                    t(placeholder),
                    InputSize::Default,
                    disabled,
                    move || on_enter(),
                )),
        )
        .child(small_button(
            action,
            ButtonVariant::Outline,
            move || disabled() || value.with(|value| value.trim().is_empty()),
            move || submit(),
        ))
        .into_element()
}

pub(super) fn tools_panel<P: Platform + Clone + 'static>(tools: Tools<P>) -> impl IntoElement {
    let Tools {
        panel,
        access,
        device,
        controls,
        host_diagnostics,
        ax_overlay,
        hub_ready,
        on_close,
    } = tools;
    let ios = device.platform == DevicePlatform::Ios;
    let can_operate = access.can_operate;
    let disabled = move || controls.disabled() || !can_operate;
    let act: Act = {
        let (access, device) = (access.clone(), device.clone());
        Rc::new(move |body, done| {
            controls::act(panel, controls, access.clone(), device.clone(), body, done)
        })
    };
    let send = {
        let act = act.clone();
        move |body: DeviceActionBody| act(body, Box::new(|_| {}))
    };
    let settings = move || {
        controls
            .detail
            .with(|detail| detail.as_ref().map(|detail| detail.settings.clone()))
    };
    let setting =
        move |read: fn(&DeviceSettings) -> Option<bool>| move || settings().and_then(|s| read(&s));
    let foreground = move || {
        controls.detail.with(|detail| {
            detail
                .as_ref()
                .and_then(|detail| detail.foreground_app.as_ref())
                .map(|app| app.id.clone())
        })
    };

    let header = view()
        .app_class(tw("flex h-9 shrink-0 items-center gap-2 border-b px-3"))
        .child(text(t("Tools")).app_class(tw("font-medium")))
        .child(when(
            move || controls.pending.get(),
            || spinner(SpinnerSize::Sm, Tone::Muted),
        ))
        .child(view().app_class(tw("flex-1")))
        .child(button(
            ButtonContent::Icon {
                icon: Icon::X,
                label: t("Close tools"),
            },
            ButtonVariant::GhostMuted,
            ButtonSize::IconXs,
            || false,
            move || on_close(),
        ));

    let status = dynamic(move || {
        if let Some(error) = controls.error.get() {
            return text(error)
                .role(AccessibilityRole::Alert)
                .app_class(tw(
                    "border-b bg-destructive/10 px-3 py-2 text-xs text-destructive",
                ))
                .into_element();
        }
        if controls.detail.with(Option::is_none) {
            return view()
                .role(AccessibilityRole::Summary)
                .app_class(tw(
                    "flex items-center gap-2 px-3 py-3 text-xs text-muted-foreground",
                ))
                .child(spinner(SpinnerSize::Sm, Tone::Muted))
                .child(text(t("Reading device settings…")))
                .into_element();
        }
        view().into_element()
    });

    let app = {
        let terminate = send.clone();
        let relaunch = send.clone();
        let open = act.clone();
        let launch = act.clone();
        section(
            "App",
            view()
                .app_class(tw("flex flex-col gap-2"))
                .child(row(
                    "Foreground",
                    dynamic(move || {
                        text(foreground().unwrap_or_else(|| "-".into()))
                            .app_class(tw("truncate font-mono text-xs"))
                    }),
                ))
                .child(dynamic(move || {
                    let terminate = terminate.clone();
                    let relaunch = relaunch.clone();
                    foreground().map(|id| {
                        let again = id.clone();
                        view()
                            .app_class(tw("flex gap-1.5"))
                            .child(small_button(
                                "Terminate",
                                ButtonVariant::Outline,
                                disabled,
                                move || terminate(DeviceActionBody::TerminateApp(id.clone())),
                            ))
                            .child(small_button(
                                "Relaunch",
                                ButtonVariant::Outline,
                                disabled,
                                move || relaunch(DeviceActionBody::LaunchApp(again.clone())),
                            ))
                    })
                }))
                .child(submit_row(
                    "https://… or myapp://",
                    "Open",
                    disabled,
                    move |url, done| open(DeviceActionBody::OpenUrl(url), done),
                ))
                .child(submit_row(
                    if ios {
                        "Bundle ID to launch"
                    } else {
                        "Package name to launch"
                    },
                    "Launch",
                    disabled,
                    move |app_id, done| launch(DeviceActionBody::LaunchApp(app_id), done),
                )),
        )
    };

    let toggle = |setting: DeviceToggleSetting| {
        let send = send.clone();
        move |value: bool| send(DeviceActionBody::SetToggle(setting.clone(), value))
    };
    let mut device_section = view()
        .app_class(tw("flex flex-col gap-2"))
        .child(row("Appearance", {
            let send = send.clone();
            toggle_group(
                t("Appearance"),
                vec![
                    GroupItem::new("light", Content::Label(t("Light"))).into(),
                    GroupItem::new("dark", Content::Label(t("Dark"))).into(),
                ],
                GroupOptions::default(),
                move || {
                    settings()
                        .and_then(|s| s.appearance.flatten())
                        .map(|appearance| match appearance {
                            DeviceAppearance::Light => vec!["light".to_owned()],
                            DeviceAppearance::Dark => vec!["dark".to_owned()],
                        })
                        .unwrap_or_default()
                },
                disabled,
                move |value| match value.first().map(String::as_str) {
                    Some("light") => send(DeviceActionBody::SetAppearance(DeviceAppearance::Light)),
                    Some("dark") => send(DeviceActionBody::SetAppearance(DeviceAppearance::Dark)),
                    _ => {}
                },
            )
        }))
        .child(row("Text size", {
            let send = send.clone();
            choice(
                "Text size",
                move || settings().and_then(|s| s.text_size.flatten()),
                &TEXT_SIZES,
                "Unknown",
                disabled,
                move |size| send(DeviceActionBody::SetTextSize(size)),
            )
        }));
    if ios {
        let glass = send.clone();
        let filter = send.clone();
        device_section = device_section
            .child(row(
                "Liquid Glass",
                toggle_group(
                    t("Liquid Glass"),
                    vec![
                        GroupItem::new("clear", Content::Label(t("Clear"))).into(),
                        GroupItem::new("tinted", Content::Label(t("Tinted"))).into(),
                    ],
                    GroupOptions::default(),
                    move || {
                        settings()
                            .and_then(|s| s.liquid_glass.flatten())
                            .map(|glass| match glass {
                                DeviceLiquidGlass::Clear => vec!["clear".to_owned()],
                                DeviceLiquidGlass::Tinted => vec!["tinted".to_owned()],
                            })
                            .unwrap_or_default()
                    },
                    move || disabled() || settings().is_none_or(|s| s.liquid_glass.is_none()),
                    move |value| match value.first().map(String::as_str) {
                        Some("clear") => {
                            glass(DeviceActionBody::SetLiquidGlass(DeviceLiquidGlass::Clear))
                        }
                        Some("tinted") => {
                            glass(DeviceActionBody::SetLiquidGlass(DeviceLiquidGlass::Tinted))
                        }
                        _ => {}
                    },
                ),
            ))
            .child(row(
                "Color filter",
                choice(
                    "Color filter",
                    move || settings().and_then(|s| s.color_filter.flatten()),
                    &COLOR_FILTERS,
                    "Unknown",
                    disabled,
                    move |value| filter(DeviceActionBody::SetColorFilter(value)),
                ),
            ));
    } else {
        let rotate = send.clone();
        device_section = device_section.child(row(
            "Orientation",
            choice(
                "Orientation",
                || None,
                &ORIENTATIONS,
                "Rotate to…",
                disabled,
                move |value| rotate(DeviceActionBody::SetOrientation(value)),
            ),
        ));
    }
    device_section = device_section.child(switch_row(
        "Reduce Motion",
        setting(|s| s.reduce_motion.flatten()),
        disabled,
        toggle(DeviceToggleSetting::ReduceMotion),
    ));
    if ios {
        device_section = device_section
            .child(switch_row(
                "Increase Contrast",
                setting(|s| s.increase_contrast.flatten()),
                disabled,
                toggle(DeviceToggleSetting::IncreaseContrast),
            ))
            .child(switch_row(
                "Reduce Transparency",
                setting(|s| s.reduce_transparency.flatten()),
                disabled,
                toggle(DeviceToggleSetting::ReduceTransparency),
            ))
            .child(switch_row(
                "Show Borders",
                setting(|s| s.show_borders.flatten()),
                disabled,
                toggle(DeviceToggleSetting::ShowBorders),
            ))
            .child(switch_row(
                "VoiceOver",
                setting(|s| s.voice_over.flatten()),
                disabled,
                toggle(DeviceToggleSetting::VoiceOver),
            ));
    } else {
        device_section = device_section.child(switch_row(
            "Network",
            setting(|s| s.network_enabled.flatten()),
            disabled,
            toggle(DeviceToggleSetting::NetworkEnabled),
        ));
    }

    let accessibility = section(
        "Accessibility",
        switch_row(
            "Overlay element frames",
            move || Some(ax_overlay.get()),
            {
                let hub_ready = hub_ready.clone();
                move || !hub_ready()
            },
            move |value| ax_overlay.set(value),
        ),
    );

    view()
        .role(AccessibilityRole::Group)
        .label(t("Device tools"))
        .test_id("device-tools")
        .app_class(tw(
            "flex min-h-0 w-72 shrink-0 flex-col border-l border-border bg-background text-sm",
        ))
        .child(header)
        .child(
            view()
                .app_class(tw("flex min-h-0 flex-1 flex-col"))
                .child(scroll_area(
                    false,
                    view()
                        .child(status)
                        .child(host_diagnostics.map(|detail| {
                            section(
                                "Host diagnostics",
                                text(detail).app_class(tw("text-xs text-muted-foreground")),
                            )
                        }))
                        .child(app)
                        .child(section(
                            if ios { "Simulator" } else { "Emulator" },
                            device_section,
                        ))
                        .child(accessibility)
                        .child(location(send.clone(), disabled, ios))
                        .child(permissions(send.clone(), disabled, ios, foreground))
                        .child(ios.then(|| push(act.clone(), disabled, foreground))),
                )),
        )
}

/// `LocationSection`.
fn location(
    send: impl Fn(DeviceActionBody) + Clone + 'static,
    disabled: impl Fn() -> bool + Copy + 'static,
    can_clear: bool,
) -> AnyElement {
    let latitude = signal(String::new());
    let longitude = signal(String::new());
    // `Number("")` is 0 in the browser, so the fields must not be blank.
    let parsed = move || {
        let lat = latitude.with(|value| value.trim().parse::<f64>().ok())?;
        let lng = longitude.with(|value| value.trim().parse::<f64>().ok())?;
        (lat.is_finite() && lng.is_finite() && lat.abs() <= 90. && lng.abs() <= 180.)
            .then_some((lat, lng))
    };
    let field = |value: Signal<String>, label: &str| {
        view()
            .app_class(tw("min-w-0 flex-1"))
            .child(text_field_with(
                value,
                t(label),
                t(label),
                InputSize::Default,
                disabled,
                || {},
            ))
    };
    let preset = send.clone();
    let set = send.clone();
    let clear = send;
    section(
        "Location",
        view()
            .app_class(tw("flex flex-col gap-2"))
            .child(
                view()
                    .app_class(tw("flex gap-1.5"))
                    .child(field(latitude, "Latitude"))
                    .child(field(longitude, "Longitude")),
            )
            .child(
                view()
                    .app_class(tw("flex flex-wrap items-center gap-1.5"))
                    .child(menu_button(
                        t("Location preset"),
                        disabled,
                        view()
                            .app_class(tw(
                                "flex h-6 w-32 items-center gap-1 rounded-md border border-input px-2 text-xs text-muted-foreground",
                            ))
                            .child(text(t("Preset…")).app_class(tw("min-w-0 flex-1 text-left")))
                            .child(icon_with_class(Icon::ChevronDown, "size-3.5 opacity-70")),
                        MenuOptions {
                            side: Placement::Bottom,
                            align: Align::Start,
                            ..Default::default()
                        },
                        menu_popup(view().children(LOCATION_PRESETS.iter().map(
                            |(name, lat, lng)| {
                                let preset = preset.clone();
                                crate::ui::menu::menu_item(
                                    t(name),
                                    Default::default(),
                                    text(t(name)),
                                    move || {
                                        latitude.set(lat.to_string());
                                        longitude.set(lng.to_string());
                                        preset(DeviceActionBody::SetLocation {
                                            latitude: *lat,
                                            longitude: *lng,
                                        });
                                    },
                                )
                                .into_element()
                            },
                        ))),
                    ))
                    .child(small_button(
                        "Set",
                        ButtonVariant::Outline,
                        move || disabled() || parsed().is_none(),
                        move || {
                            if let Some((latitude, longitude)) = parsed() {
                                set(DeviceActionBody::SetLocation {
                                    latitude,
                                    longitude,
                                });
                            }
                        },
                    ))
                    .child(can_clear.then(|| {
                        small_button("Clear", ButtonVariant::Ghost, disabled, move || {
                            latitude.set(String::new());
                            longitude.set(String::new());
                            clear(DeviceActionBody::ClearLocation);
                        })
                    })),
            ),
    )
}

/// `PermissionsSection`: the typed app id, or the foreground app's.
fn permissions(
    send: impl Fn(DeviceActionBody) + Clone + 'static,
    disabled: impl Fn() -> bool + Copy + 'static,
    can_reset: bool,
    foreground: impl Fn() -> Option<String> + Copy + 'static,
) -> AnyElement {
    let app_id = signal(String::new());
    let permission = signal(DevicePermission::Camera);
    let options: &'static [(DevicePermission, &'static str)] = if can_reset {
        &IOS_PERMISSIONS
    } else {
        &ANDROID_PERMISSIONS
    };
    let resolved = move || {
        let typed = app_id.with(|value| value.trim().to_owned());
        if typed.is_empty() {
            foreground().unwrap_or_default()
        } else {
            typed
        }
    };
    let decide = move |decision: DevicePermissionDecision| {
        let send = send.clone();
        move || {
            let app_id = resolved();
            if !app_id.is_empty() {
                send(DeviceActionBody::SetPermission {
                    app_id,
                    permission: permission.get_untracked(),
                    decision: decision.clone(),
                });
            }
        }
    };
    let blocked = move || disabled() || resolved().is_empty();
    section(
        "Permissions",
        view()
            .app_class(tw("flex flex-col gap-2"))
            .child(dynamic(move || {
                let placeholder = foreground().unwrap_or_else(|| t("App ID"));
                text_field_with(
                    app_id,
                    placeholder.clone(),
                    t("App ID"),
                    InputSize::Default,
                    disabled,
                    || {},
                )
            }))
            .child(
                view()
                    .app_class(tw("flex flex-wrap items-center gap-1.5"))
                    .child(choice(
                        "Permission",
                        move || Some(permission.get()),
                        options,
                        "Unknown",
                        disabled,
                        move |value| permission.set(value),
                    ))
                    .child(small_button(
                        "Grant",
                        ButtonVariant::Outline,
                        blocked,
                        decide(DevicePermissionDecision::Grant),
                    ))
                    .child(small_button(
                        "Revoke",
                        ButtonVariant::Outline,
                        blocked,
                        decide(DevicePermissionDecision::Revoke),
                    ))
                    .child(can_reset.then(|| {
                        small_button(
                            "Reset",
                            ButtonVariant::Ghost,
                            blocked,
                            decide(DevicePermissionDecision::Reset),
                        )
                    })),
            ),
    )
}

/// The iOS push section: a notification to the foreground app.
fn push(
    act: Act,
    disabled: impl Fn() -> bool + Copy + 'static,
    foreground: impl Fn() -> Option<String> + Copy + 'static,
) -> AnyElement {
    section(
        "Push notification",
        view()
            .app_class(tw("flex flex-col gap-2"))
            .child(submit_row(
                "Alert text",
                "Send",
                move || disabled() || foreground().is_none(),
                move |payload, done| match foreground() {
                    Some(app_id) => act(DeviceActionBody::SendPush { app_id, payload }, done),
                    None => done(false),
                },
            ))
            .child(when(
                move || foreground().is_none(),
                || text(t("Open an app first.")).app_class(tw("text-xs text-muted-foreground")),
            )),
    )
}
