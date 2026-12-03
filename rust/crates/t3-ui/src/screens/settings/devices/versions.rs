//! The tool versions popover. Port of `DeviceToolVersions.tsx`.

use super::Page;
use crate::screens::settings::shell::region;
use crate::{
    i18n::{Value, t, tr},
    theme::tw,
    ui::{
        icon::{Icon, icon_with_class},
        popover::{
            PopoverOptions, popover, popover_create_handle, popover_title, popover_trigger_reactive,
        },
    },
};
use nsh_core::prelude::*;
use t3_contracts::device::{DeviceHostKind, DeviceToolVersion};

fn row(label: String, value: String) -> AnyElement {
    view()
        .app_class(tw("flex justify-between gap-6 text-xs"))
        .child(text(label).app_class(tw("text-muted-foreground")))
        .child(text(value).app_class(tw("text-right font-mono")))
        .into_element()
}

/// The version `DeviceToolVersions` puts on its trigger.
fn shown_version(tool: &DeviceToolVersion) -> Option<String> {
    tool.running_version.clone().or_else(|| {
        if tool.installed_versions.contains(&tool.required_version) {
            Some(tool.required_version.clone())
        } else {
            let mut versions = tool.installed_versions.clone();
            versions.sort_by(|a, b| natural(a, b));
            versions.pop()
        }
    })
}

/// `localeCompare(…, { numeric: true })` for dotted versions.
fn natural(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |s: &str| -> Vec<(u64, String)> {
        s.split(|c: char| !c.is_ascii_alphanumeric())
            .map(|part| (part.parse().unwrap_or(0), part.to_owned()))
            .collect()
    };
    parts(a).cmp(&parts(b))
}

pub(super) fn versions(p: Page, hub: bool) -> AnyElement {
    let Some(primary) = p.primary else {
        return view().into_element();
    };
    let handle = popover_create_handle();
    let name = if hub { "Device hub" } else { "Agent device" };
    let tool = move || {
        primary.state.get().and_then(|state| {
            state
                .hosts
                .iter()
                .find(|host| host.kind == DeviceHostKind::Local)
                .and_then(|host| host.tools.as_ref()?.as_ref())
                .map(|tools| {
                    if hub {
                        tools.hub.clone()
                    } else {
                        tools.agent.clone()
                    }
                })
        })
    };
    let label = move || {
        let summary = match tool() {
            Some(tool) => match shown_version(&tool) {
                Some(version) => tr("version {version}", &[("version", Value::Text(version))]),
                None => t("not installed"),
            },
            None => t("version unknown"),
        };
        tr(
            "{tool}: {summary}. Show details",
            &[
                ("tool", Value::Text(t(name))),
                ("summary", Value::Text(summary)),
            ],
        )
    };
    let trigger = popover_trigger_reactive(
        handle,
        move || crate::i18n::Text::content(label()),
        || false,
        icon_with_class(Icon::Info, "size-3.5"),
    );
    popover(
        handle,
        PopoverOptions {
            align: Align::End,
            ..Default::default()
        },
        trigger,
        move || {
            view()
                .child(popover_title(t(name)))
                .child(dynamic(move || match tool() {
                    Some(tool) => view()
                        .app_class(tw("mt-4 flex flex-col gap-1"))
                        .child(row(
                            t("Running"),
                            tool.running_version
                                .clone()
                                .unwrap_or_else(|| t("Not running")),
                        ))
                        .child(row(t("Required"), tool.required_version.clone()))
                        .child(row(
                            t("Installed"),
                            if tool.installed_versions.is_empty() {
                                t("None")
                            } else {
                                tool.installed_versions.join(", ")
                            },
                        ))
                        .into_element(),
                    None => text(t("Versions have not been checked."))
                        .app_class(tw("mt-3 text-xs text-muted-foreground"))
                        .into_element(),
                }))
                .child(
                    text(t("Tools update automatically on this host when needed.")).app_class(tw(
                        "mt-4 border-t border-border/50 pt-3 text-xs text-muted-foreground",
                    )),
                )
                .child(dynamic(move || {
                    p.tool_error
                        .get()
                        .filter(|(failed_hub, _)| *failed_hub == hub)
                        .map(|(_, message)| {
                            text(message)
                                .role(AccessibilityRole::Alert)
                                .app_class(tw("mt-2 text-xs text-destructive"))
                        })
                }))
                .into_element()
        },
    )
    .into_element()
}

/// Install and start progress of this machine's device tools, with a retry for a failed start.
/// Port of `DeviceHostUpdates.tsx` as the Devices page shows it (the local host only).
pub(super) fn host_updates(p: Page) -> AnyElement {
    use crate::ui::button::{ButtonContent, ButtonSize, ButtonVariant, button};
    use std::rc::Rc;
    use t3_client::preview::device::can_retry_host;
    use t3_contracts::device::DeviceHostStatus;

    let retry_alert = dynamic(move || {
        p.retry_error.get().map(|message| {
            text(message)
                .role(AccessibilityRole::Alert)
                .app_class(tw("text-xs text-destructive"))
        })
    });
    let Some(primary) = p.primary else {
        return retry_alert.into_element();
    };
    let retrying = signal(false);
    view()
        .app_class(tw("flex flex-col gap-2"))
        .child(region(
            move || {
                let state = primary.state.get()?;
                if state.host_status == DeviceHostStatus::Disabled {
                    return None;
                }
                let host = state
                    .hosts
                    .iter()
                    .find(|host| host.kind == DeviceHostKind::Local)?;
                let status = state.host_statuses.get(&host.id)?;
                let fallback = match status.status {
                    DeviceHostStatus::Installing => "Installing device tools…",
                    DeviceHostStatus::Starting => "Starting device tools…",
                    DeviceHostStatus::Failed => "Device support could not start.",
                    _ => return None,
                };
                Some((
                    host.id.clone(),
                    host.label.0.clone(),
                    status
                        .detail
                        .clone()
                        .flatten()
                        .unwrap_or_else(|| t(fallback)),
                    status.status == DeviceHostStatus::Failed,
                    can_retry_host(&state, &host.id),
                    Rc::clone(&state),
                ))
            },
            move |entry| {
                entry.map(|(id, label, detail, failed, retryable, state)| {
                    view()
                        .role(if failed {
                            AccessibilityRole::Alert
                        } else {
                            AccessibilityRole::Summary
                        })
                        .app_class(tw(
                            "flex items-start gap-3 rounded-md border border-border/60 px-3 py-2 text-xs",
                        ))
                        .child(
                            view()
                                .app_class(tw("flex min-w-0 flex-1 flex-col"))
                                .child(text(label).app_class(tw("font-medium")))
                                .child(text(detail).app_class(tw("text-muted-foreground")))
                                .child(failed.then(|| {
                                    text(t("Check the host connection and network access, then retry. Your device settings are saved."))
                                        .app_class(tw("mt-1 text-muted-foreground"))
                                })),
                        )
                        .child(retryable.then(|| {
                            let run = move || {
                                if retrying.get_untracked()
                                    || p.tool_pending.get_untracked().is_some()
                                {
                                    return;
                                }
                                retrying.set(true);
                                p.retry_error.set(None);
                                let (session, id, state) =
                                    (primary.session.get(), id.clone(), Rc::clone(&state));
                                p.tool_tasks.spawn(async move {
                                    match session.retry_host(&state, id).await {
                                        Ok(next) => {
                                            let _ = primary.state.try_set(Some(Rc::new(next)));
                                        }
                                        Err(err) => {
                                            let _ = p.retry_error.try_set(Some(err.to_string()));
                                        }
                                    }
                                    let _ = retrying.try_set(false);
                                });
                            };
                            button(
                                ButtonContent::Label(t(if retrying.get() { "Retrying…" } else { "Retry" })),
                                ButtonVariant::Outline,
                                ButtonSize::Compact,
                                move || retrying.get() || !primary.session.get().can_operate(),
                                run,
                            )
                        }))
                        .into_element()
                })
            },
        ))
        .child(retry_alert)
        .into_element()
}
