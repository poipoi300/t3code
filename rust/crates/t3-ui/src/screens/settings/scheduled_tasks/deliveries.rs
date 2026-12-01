use nsh_core::prelude::*;
use t3_client::{
    services::resources::Resource,
    types::{EnvironmentId, ProjectId},
};
use t3_contracts::{
    base_schemas::ScheduledTaskId,
    scheduled_task::{
        ScheduledTaskWebhookDelivery, ScheduledTaskWebhookDeliveryId,
        ScheduledTaskWebhookDeliveryOutcome as Outcome,
        ScheduledTaskWebhookDeliverySummaryOutcome as SummaryOutcome,
    },
};

use super::{Services, observe};
use crate::{
    i18n::{Text, t, tr},
    screens::settings::shell::{SettingsContext, region},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            PopupOptions, dialog, dialog_description, dialog_footer, dialog_header, dialog_panel,
            dialog_popup, dialog_title,
        },
    },
};

#[derive(Clone, PartialEq)]
pub(super) struct Target {
    pub environment: EnvironmentId,
    pub id: ScheduledTaskId,
    pub project: ProjectId,
    pub title: String,
}

pub(super) fn screen(
    context: SettingsContext,
    service: Stored<Services>,
    target: Target,
    close: impl Fn() + Copy + 'static,
) -> impl IntoElement {
    let target = stored(target);
    let open = signal(true);
    let selected = signal(None::<ScheduledTaskWebhookDeliveryId>);
    let available = move || {
        context.revision();
        target.with(|target| {
            context.view().is_some_and(|view| {
                view.scope
                    .contains_project(&target.environment, &target.project)
            }) && service.with(|service| service.0.can_manage_tasks(&target.environment))
        })
    };
    let lease = target.with(|target| {
        service.with(|service| service.0.deliveries(&target.environment, target.id.clone()))
    });
    let refresh = stored(lease.resource().clone());
    let list = target.with(|target| {
        observe(
            context,
            service,
            &target.environment,
            lease,
            Resource::settled_snapshot_for_session,
        )
    });
    let content = move || {
        region(
            move || {
                let available = available();
                (available, selected.get())
            },
            move |(available, selected_id)| {
                if !available {
                    return text(t("Deliveries are unavailable in this connection."))
                        .into_element();
                }
                if let Some(selected_id) = selected_id {
                    let details = target.with(|target| {
                        let lease = service.with(|service| {
                            service
                                .0
                                .delivery(&target.environment, target.id.clone(), selected_id)
                        });
                        observe(
                            context,
                            service,
                            &target.environment,
                            lease,
                            Resource::settled_snapshot_for_session,
                        )
                    });
                    return region(
                        move || details.get(),
                        move |state| {
                            if state.error.is_some() {
                                return text(t("Could not load webhook delivery.")).into_element();
                            }
                            state.value.map_or_else(
                                || text(t("Loading delivery…")).into_element(),
                                |entry| detail(&entry.delivery).into_element(),
                            )
                        },
                    )
                    .into_element();
                }
                region(
                    move || list.get(),
                    move |state| {
                        if state.error.is_some() {
                            return text(t("Could not load webhook deliveries.")).into_element();
                        }
                        let Some(data) = state.value else {
                            return text(t("Loading deliveries…")).into_element();
                        };
                        if data.deliveries.is_empty() {
                            return text(t("No requests yet.")).into_element();
                        }
                        view()
                            .app_class(tw("flex flex-col gap-2"))
                            .child(
                                data.deliveries
                                    .iter()
                                    .map(|entry| {
                                        let id = entry.id.clone();
                                        let status = format!(
                                            "{} · {} · {}",
                                            t(outcome_label(
                                                &entry.outcome,
                                                entry.pending_window.flatten() == Some(true)
                                            )),
                                            entry.method.0,
                                            entry.received_at.0,
                                        );
                                        let reason = matches!(
                                            entry.outcome,
                                            SummaryOutcome::Known(Outcome::Filtered)
                                        )
                                        .then_some(entry.error.as_deref())
                                        .flatten()
                                        .filter(|reason| !reason.is_empty());
                                        let count = entry.missing_fields.len();
                                        let placeholders = match count {
                                            0 => None,
                                            1 => Some(t("1 empty placeholder")),
                                            _ => Some(tr(
                                                "{count} empty placeholders",
                                                &[("count", t3_i18n::Value::Text(count.to_string()))],
                                            )),
                                        };
                                        let label = std::iter::once(status.as_str())
                                            .chain(reason)
                                            .chain(placeholders.as_deref())
                                            .collect::<Vec<_>>()
                                            .join(" · ");
                                        nsh_base::button()
                                            .accessibility_label(Some(label.into()))
                                            .app_class(tw(
                                                "flex flex-col items-start gap-1 rounded-md border border-border px-3 py-2 text-sm hover:bg-accent focus-visible:ring-2 focus-visible:ring-ring",
                                            ))
                                            .on_press(move || selected.set(Some(id.clone())))
                                            .child(text(status).app_class(tw("text-sm font-medium")))
                                            .child(reason.map(|reason| {
                                                text(reason.to_owned()).app_class(tw("text-xs text-muted-foreground"))
                                            }))
                                            .child(placeholders.map(|label| {
                                                text(label).app_class(tw("text-xs text-muted-foreground"))
                                            }))
                                            .into_element()
                                    })
                                    .collect::<Vec<_>>(),
                            )
                            .into_element()
                    },
                )
                .into_element()
            },
        )
    };
    dialog(open, move |state| {
        state.on_open_change(move |open| {
            if !open {
                close();
            }
        });
        dialog_popup(state, PopupOptions::default(), move || {
            let header = dialog_header(
                state,
                view()
                    .child(dialog_title(state, move || {
                        Text::content(tr(
                            "Deliveries · {title}",
                            &[(
                                "title",
                                t3_i18n::Value::Text(target.with(|target| target.title.clone())),
                            )],
                        ))
                    }))
                    .child(dialog_description(state, || {
                        Text::from("Recent requests to this task's webhook URL.")
                    })),
            );
            let panel = dialog_panel(state, content());
            let footer = dialog_footer(
                state,
                Default::default(),
                view()
                    .app_class(tw("flex gap-2"))
                    .child(region(
                        move || selected.get().is_some(),
                        move |detail| {
                            if detail {
                                button(
                                    ButtonContent::Label(t("Back")),
                                    ButtonVariant::Outline,
                                    ButtonSize::Sm,
                                    || false,
                                    move || selected.set(None),
                                )
                                .into_element()
                            } else {
                                button(
                                    ButtonContent::Label(t("Refresh")),
                                    ButtonVariant::Outline,
                                    ButtonSize::Sm,
                                    move || !available() || list.with(|state| state.loading),
                                    move || refresh.with(|resource| resource.invalidate()),
                                )
                                .into_element()
                            }
                        },
                    ))
                    .child(button(
                        ButtonContent::Label(t("Done")),
                        ButtonVariant::Default,
                        ButtonSize::Sm,
                        || false,
                        close,
                    )),
            );
            vec![
                header.into_element(),
                panel.into_element(),
                footer.into_element(),
            ]
        })
    })
}

fn outcome_label(outcome: &SummaryOutcome, pending: bool) -> &'static str {
    if pending {
        return "Waiting to coalesce";
    }
    use Outcome::*;
    match outcome {
        SummaryOutcome::Known(Accepted) => "Accepted",
        SummaryOutcome::Known(DispatchFailed) => "Failed to start",
        SummaryOutcome::Known(Duplicate) => "Duplicate",
        SummaryOutcome::Known(Coalesced) => "Coalesced",
        SummaryOutcome::Known(RejectedSignature) => "Rejected signature",
        SummaryOutcome::Known(Disabled) => "Disabled",
        SummaryOutcome::Known(RateLimited) => "Rate limited",
        SummaryOutcome::Known(Expired) => "Too old",
        SummaryOutcome::Known(Filtered) => "Filtered",
        SummaryOutcome::Other(_) => "Unknown outcome",
    }
}

fn detail(entry: &ScheduledTaskWebhookDelivery) -> impl IntoElement {
    let pending = entry.pending_window.flatten() == Some(true);
    let status = outcome_label(&entry.outcome, pending);
    view()
        .app_class(tw("flex flex-col gap-3"))
        .child(text(format!(
            "{} · {} · {}",
            t(status),
            entry.method.0,
            entry.received_at.0
        )))
        .child(
            entry
                .signature_verified
                .then(|| text(t("Signature verified"))),
        )
        .child(
            entry
                .error
                .as_ref()
                .filter(|error| !error.is_empty())
                .map(|error| {
                    text(error.clone()).app_class(tw(
                        if matches!(entry.outcome, SummaryOutcome::Known(Outcome::Filtered)) {
                            "text-sm text-muted-foreground"
                        } else {
                            "text-sm text-destructive"
                        },
                    ))
                }),
        )
        .child(block(
            if pending {
                "Scheduled run"
            } else {
                "Prompt sent to the agent"
            },
            entry.rendered_prompt.clone().unwrap_or_else(|| {
                t(if pending {
                    "Run scheduled when the window closes; no run started yet."
                } else {
                    "No run was started for this request."
                })
            }),
        ))
        .child(
            (!entry.missing_fields.is_empty())
                .then(|| block("Empty placeholders", entry.missing_fields.join(", "))),
        )
        .child(block(
            "Headers",
            entry
                .headers
                .iter()
                .map(|(key, value)| format!("{key}: {value}"))
                .collect::<Vec<_>>()
                .join("\n"),
        ))
        .child((!entry.query.is_empty()).then(|| block("Query", entry.query.clone())))
        .child(block(
            if entry.body_truncated {
                "Body (truncated)"
            } else {
                "Body"
            },
            if entry.body.is_empty() {
                t("(empty)")
            } else {
                entry.body.clone()
            },
        ))
}

fn block(label: &'static str, content: String) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-col gap-1"))
        .child(text(t(label)).app_class(tw("text-sm font-medium")))
        .child(
            text(content)
                .select_text()
                .app_class(tw("rounded bg-muted p-2 text-xs")),
        )
}
