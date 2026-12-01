use super::{Command, Panel, diagnostics, host_progress, notice, platform_name};
use crate::{
    i18n::{Text, Value, t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{PopupOptions, dialog, dialog_close},
        icon::{Icon, icon_with_class},
        skeleton::{SpinnerSize, Tone, spinner},
        switch::{ControlState, Size, switch},
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
        wizard::{
            WizardSize, WizardStepsOptions, wizard_footer, wizard_header, wizard_panel,
            wizard_popup, wizard_steps,
        },
    },
};
use nsh_core::prelude::*;
use std::rc::Rc;
use t3_client::{
    platform::Platform,
    preview::device::{android_discovery_uncertain, hosts, hub_readiness},
};
use t3_contracts::device::{
    DeviceConfigureInput, DeviceHostKind, DeviceHostStatus, DevicePlatform,
    DevicePlatformAvailability, DeviceServiceState,
};

pub(super) fn wizard<P: Platform + Clone + 'static>(panel: Panel<P>) -> impl IntoElement {
    let open = signal(true);
    let step = signal(0_usize);
    let blocked = move || {
        panel.pending.with(Option::is_some)
            || panel
                .current_frame()
                .is_none_or(|frame| hub_readiness(&frame.state).1)
    };
    dialog(open, move |dialog| {
        dialog.on_open_change(move |next| {
            open.set(next);
            if !next && untracked(|| panel.selected()) {
                panel.dismiss(true);
            }
        });
        wizard_popup(
            dialog,
            WizardSize::Default,
            PopupOptions {
                show_close_button: false,
                ..Default::default()
            },
            move || {
                view().app_class(tw("flex min-w-0 flex-col"))
                .child(wizard_header(
                    dialog,
                    || Text::from("Set up devices"),
                    Some(Rc::new(|| Text::from("Review what runs on this environment before using simulators and emulators."))),
                    None,
                    Some(wizard_steps(
                        || vec!["Device hub".into(), "Simulators".into(), "Agent access".into()],
                        step,
                        WizardStepsOptions {
                            is_step_disabled: Some(Rc::new(move |requested| blocked() || requested > step.get())),
                            on_step_change: Some(Rc::new(move |requested| {
                                if !blocked() && requested <= step.get_untracked() {
                                    step.set(requested);
                                }
                            })),
                            ..Default::default()
                        },
                    ).into_element()),
                ))
                .child(wizard_panel(dialog, false, false, dynamic(move || {
                    panel.current_frame().map(|frame| panel_body(panel, step.get(), &frame.state, frame.access))
                })))
                .child(wizard_footer(dialog, None, dynamic(move || {
                    let current = step.get();
                    let pending = panel.pending.with(Option::is_some);
                    let saving = panel.pending.with(|pending| pending.as_ref().is_some_and(|pending| {
                        matches!(&pending.command, Command::Configure(input) if input.onboarding_completed == Some(Some(true)))
                    }));
                    let frame = panel.current_frame();
                    let disabled = pending || frame.as_ref().is_none_or(|frame| {
                        !hub_readiness(&frame.state).0 || (current == 2 && !frame.access.can_configure)
                    });
                    view().app_class(tw("flex justify-end gap-2"))
                        .child(if current == 0 {
                            dialog_close(dialog, ButtonContent::Label(t("Cancel")), ButtonVariant::Outline, ButtonSize::Default, || false).into_element()
                        } else {
                            button(ButtonContent::Label(t("Back")), ButtonVariant::Outline, ButtonSize::Default,
                                blocked, move || {
                                    if !blocked() { step.update(|step| *step -= 1); }
                                }).into_element()
                        })
                        .child(button(
                            ButtonContent::Label(t(match (current, saving) {
                                (2, true) => "Saving…",
                                (2, false) => "Done",
                                _ => "Continue",
                            })),
                            ButtonVariant::Default,
                            ButtonSize::Default,
                            move || disabled,
                            move || {
                                if let Some(frame) = untracked(|| panel.current_frame())
                                    && hub_readiness(&frame.state).0
                                    && !panel.pending.with_untracked(Option::is_some)
                                {
                                    if current < 2 {
                                        step.set(current + 1);
                                    } else if frame.access.can_configure {
                                        panel.run(frame.access, Command::Configure(DeviceConfigureInput {
                                            enabled: None, agent_access_enabled: None, onboarding_completed: Some(Some(true)),
                                        }));
                                    }
                                }
                            },
                        ))
                })))
            },
        )
    })
}

fn panel_body<P: Platform + Clone + 'static>(
    panel: Panel<P>,
    step: usize,
    state: &DeviceServiceState,
    access: super::DeviceAccess,
) -> impl IntoElement + use<P> {
    let enabled = state.host_status != DeviceHostStatus::Disabled;
    let (ready, busy) = hub_readiness(state);
    let pending = panel.pending.get().map(|pending| pending.command);
    let blocked = busy || pending.is_some();
    let can_configure = access.can_configure;
    let hub_pending =
        matches!(&pending, Some(Command::Configure(input)) if input.enabled.is_some());
    let agent_pending = matches!(&pending, Some(Command::Configure(input)) if input.enabled.is_none() && input.agent_access_enabled.is_some());
    let checking = matches!(&pending, Some(Command::List));
    let local_platforms_unavailable = hosts(state).any(|host| {
        host.kind == DeviceHostKind::Local
            && !host.platforms.iter().any(|platform| platform.available)
    });

    view().app_class(tw("flex flex-col gap-4"))
        .child(host_progress(panel, state, &access))
        .child((step == 0).then(|| {
            let access = access.clone();
            let updating = hub_pending || (busy && !agent_pending);
            view().app_class(tw("flex flex-col gap-3"))
                .child(heading("Enable the device hub"))
                .child(toggle(
                    "Enable device hub",
                    "Enable this environment to open simulators and emulators, whether they run here or on a remote device host.",
                    enabled,
                    !can_configure || blocked,
                    move |enabled| panel.run(access.clone(), Command::Configure(DeviceConfigureInput {
                        enabled: Some(Some(enabled)),
                        agent_access_enabled: (!enabled).then_some(Some(false)),
                        onboarding_completed: None,
                    })),
                ))
                .child((updating || ready).then(|| {
                    status(updating, if updating {
                        match state.host_status {
                            DeviceHostStatus::Installing => "Installing device hub…",
                            DeviceHostStatus::Starting => "Starting device hub…",
                            _ => "Updating device hub…",
                        }
                    } else {
                        "Device hub is ready."
                    })
                }))
        }))
        .child((step == 1 || (step == 0 && enabled && local_platforms_unavailable)).then(|| {
            let access = access.clone();
            view().app_class(tw("flex flex-col gap-3"))
                .child(heading("Check simulator support"))
                .child(platform_status(state, DevicePlatform::Ios))
                .child(platform_status(state, DevicePlatform::Android))
                .child(hosts(state).filter(|host| !host.platforms.is_empty()).map(|host| {
                    view().app_class(tw("flex flex-wrap items-center gap-x-3 gap-y-1 text-xs text-muted-foreground"))
                        .child(text(host.label.0.clone()))
                        .child(host.platforms.iter().map(|platform| host_availability(platform).into_element()).collect::<Vec<_>>())
                        .into_element()
                }).collect::<Vec<_>>())
                .child(diagnostics(state).map(|item| {
                    text(format!("{}: {}", item.label, item.detail))
                        .role(AccessibilityRole::Summary)
                        .app_class(tw("text-xs text-muted-foreground"))
                        .into_element()
                }).collect::<Vec<_>>())
                .child(text(t("You can use either platform. Fixing a missing platform does not block the other one."))
                    .app_class(tw("text-xs text-muted-foreground")))
                .child(view().items_start().child(button(
                    ButtonContent::Label(t(if checking { "Checking…" } else { "Check again" })),
                    ButtonVariant::Outline,
                    ButtonSize::Compact,
                    move || !enabled || blocked,
                    move || panel.run(access.clone(), Command::List),
                )))
        }))
        .child((step == 2).then(|| {
            view().app_class(tw("flex flex-col gap-3"))
                .child(heading("Allow agent control"))
                .child(toggle(
                    "Allow agents to control devices",
                    "Allow new agent sessions in this environment to start and control local and remote devices, with required tools set up automatically.",
                    state.agent_access_enabled,
                    !can_configure || !enabled || blocked,
                    move |agent| panel.run(access.clone(), Command::Configure(DeviceConfigureInput {
                        enabled: None,
                        agent_access_enabled: Some(Some(agent)),
                        onboarding_completed: None,
                    })),
                ))
                .child(if agent_pending {
                    Some(status(true, match state.host_status {
                        DeviceHostStatus::Installing => "Installing agent tools…",
                        DeviceHostStatus::Starting => "Starting agent tools…",
                        _ => "Updating agent access…",
                    }))
                } else {
                    (state.agent_access_enabled && ready && hosts(state).any(|host| host.agent_device_installed))
                        .then(|| status(false, "Agent tools are ready."))
                })
                .child(text(t("Leave this off to keep manual device controls without giving agents access."))
                    .app_class(tw("text-xs text-muted-foreground")))
        }))
        .child((state.host_status == DeviceHostStatus::Failed).then(|| state.host_status_detail.clone().flatten()).flatten()
            .map(|detail| text(detail).role(AccessibilityRole::Alert).app_class(tw("text-xs text-destructive"))))
        .child(panel.error.get().map(|error| notice(error, move || panel.error.set(None))))
}

fn heading(source: &'static str) -> impl IntoElement {
    text(t(source))
        .role(AccessibilityRole::Header)
        .app_class(tw("text-sm font-medium"))
}

fn toggle(
    label: &'static str,
    description: &'static str,
    checked: bool,
    disabled: bool,
    on_change: impl Fn(bool) + 'static,
) -> impl IntoElement {
    view()
        .app_class(tw("flex items-start justify-between gap-4"))
        .child(text(t(description)).app_class(tw("min-w-0 flex-1 text-sm text-muted-foreground")))
        .child(switch(
            label,
            ControlState {
                checked: Prop::new(checked),
                disabled: Prop::new(disabled),
                ..Default::default()
            },
            Size::Default,
            on_change,
        ))
}

fn status(pending: bool, message: &'static str) -> impl IntoElement {
    view()
        .role(AccessibilityRole::Summary)
        .app_class(tw("flex items-center gap-2 text-xs text-muted-foreground"))
        .child(if pending {
            spinner(SpinnerSize::Xs, Tone::Muted).into_element()
        } else {
            icon_with_class(Icon::Check, "size-3 text-success").into_element()
        })
        .child(text(t(message)))
}

fn host_availability(platform: &DevicePlatformAvailability) -> impl IntoElement {
    let label = match (&platform.platform, platform.available) {
        (DevicePlatform::Ios, true) => "iOS available",
        (DevicePlatform::Ios, false) => "iOS unavailable",
        (DevicePlatform::Android, true) => "Android available",
        (DevicePlatform::Android, false) => "Android unavailable",
    };
    let reason = platform
        .reason
        .clone()
        .flatten()
        .unwrap_or_else(|| t(label));
    view()
        .focusable(true)
        .label(t(label))
        .app_class(tw("flex items-center gap-1 text-xs text-muted-foreground"))
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions::default(),
            text(reason).app_class(tw("text-xs")),
        ))
        .child(icon_with_class(
            if platform.available {
                Icon::Check
            } else {
                Icon::Minus
            },
            "size-3",
        ))
        .child(text(t(label)))
}

fn platform_status(state: &DeviceServiceState, platform: DevicePlatform) -> impl IntoElement {
    let (ready, message) = platform_setup_status(state, &platform);
    view()
        .app_class(tw(
            "flex gap-2 rounded-md border border-border/60 px-3 py-2",
        ))
        .child(icon_with_class(
            if ready {
                Icon::Check
            } else {
                Icon::CircleAlert
            },
            if ready {
                "mt-0.5 size-4 shrink-0 text-success"
            } else {
                "mt-0.5 size-4 shrink-0 text-muted-foreground"
            },
        ))
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-col"))
                .child(heading(platform_name(&platform)))
                .child(text(message).app_class(tw("text-xs text-muted-foreground"))),
        )
}

fn platform_setup_status(state: &DeviceServiceState, platform: &DevicePlatform) -> (bool, String) {
    let has_devices = state
        .devices
        .iter()
        .any(|device| &device.platform == platform);
    let ios = *platform == DevicePlatform::Ios;
    if !ios && !has_devices && android_discovery_uncertain(state) {
        return (
            false,
            t("The Android device list may be incomplete. Check the device host and try again."),
        );
    }
    let mut available = Vec::new();
    let mut first_reason = None;
    for (host, support) in hosts(state)
        .flat_map(|host| host.platforms.iter().map(move |support| (host, support)))
        .filter(|(_, support)| &support.platform == platform)
    {
        if available.is_empty() && first_reason.is_none() {
            first_reason = Some(support.reason.clone().flatten());
        }
        if support.available {
            available.push(host);
        }
    }
    let Some(first) = available.first() else {
        return (
            false,
            first_reason.flatten().unwrap_or_else(|| {
                t(if ios {
                    "iOS support was not detected."
                } else {
                    "Android support was not detected."
                })
            }),
        );
    };
    let is_ready = |host: &&t3_contracts::device::DeviceHostSummary| {
        state
            .host_statuses
            .get(&host.id)
            .is_some_and(|status| status.status == DeviceHostStatus::Ready)
            || (host.kind == DeviceHostKind::Local && state.host_status == DeviceHostStatus::Ready)
    };
    if !has_devices && available.iter().any(is_ready) {
        let incomplete = available.iter().filter(|host| is_ready(host)).any(|host| {
            state
                .host_statuses
                .get(&host.id)
                .and_then(|status| status.incomplete_platforms.as_ref()?.as_ref())
                .is_some_and(|platforms| platforms.contains(platform))
        });
        return (
            false,
            if incomplete {
                tr(
                    "No {platform} devices were listed because device discovery reported a problem.",
                    &[("platform", Value::Text(t(platform_name(platform))))],
                )
            } else if ios {
                t(
                    "Xcode is installed, but no iOS Simulator is available. Install a runtime in Xcode Settings → Components.",
                )
            } else {
                t(
                    "The Android SDK is installed, but no virtual device exists. Create one in Android Studio → Device Manager.",
                )
            },
        );
    }
    let remote = available
        .iter()
        .all(|host| host.kind != DeviceHostKind::Local)
        .then_some(first);
    (
        true,
        match (remote, ios) {
            (Some(host), _) if host.kind == DeviceHostKind::Eas => tr(
                if ios {
                    "{host} starts iOS Simulators in the cloud with EAS Simulator."
                } else {
                    "{host} starts Android emulators in the cloud with EAS Simulator."
                },
                &[("host", Value::Text(host.label.0.clone()))],
            ),
            (Some(host), _) => tr(
                if ios {
                    "Xcode and iOS Simulator are available on {host}."
                } else {
                    "The Android SDK and Emulator are available on {host}."
                },
                &[("host", Value::Text(host.label.0.clone()))],
            ),
            (None, true) => t("Xcode and iOS Simulator are available."),
            (None, false) => t("The Android SDK and Emulator are available."),
        },
    )
}
