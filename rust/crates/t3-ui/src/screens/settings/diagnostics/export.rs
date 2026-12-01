use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    ClientError,
    services::settings::{scope::ScopeKindName, sessions::BoundSettingsSession},
};
use t3_contracts::{
    auth::AuthEnvironmentScope as Scope,
    rpc::WsServerCheckOtlpEndpointRpc,
    server::{OtlpEndpointCheckInput, OtlpEndpointCheckResult, OtlpEndpointSource, OtlpSignal},
};

use super::{action, note};
use crate::{
    i18n::t,
    runtime::tasks::TaskOwner,
    screens::settings::shell::{SettingsContext, region, settings_section},
    theme::tw,
    ui::toast,
};

#[derive(Clone, PartialEq)]
struct Endpoint {
    key: &'static str,
    label: &'static str,
    signal: OtlpSignal,
    value: String,
    source: Option<OtlpEndpointSource>,
}

/// Save state that outlives the form: a saved setting changes the configuration, which
/// rebuilds the form below.
#[derive(Clone, Copy)]
struct Saving {
    pending: Signal<bool>,
    status: Signal<&'static str>,
}

pub(super) fn section(
    context: SettingsContext,
    bound: Stored<BoundSettingsSession>,
) -> impl IntoElement {
    let saving = Saving {
        pending: signal(false),
        status: signal(""),
    };
    settings_section(
        "telemetry-export",
        "OpenTelemetry export".into(),
        region(
            move || {
                context.revision();
                let view = context.view()?;
                let config = view.selected.representative.as_ref()?.config.as_ref()?;
                if view.scope.kind_name() != ScopeKindName::Environment {
                    return None;
                }
                let running = &config.observability;
                let saved = &config.settings.observability;
                Some((
                    config.environment.capabilities.otlp_endpoint_check == Some(true),
                    [
                        Endpoint {
                            key: "otlpTracesUrl",
                            label: "Traces endpoint",
                            signal: OtlpSignal::Traces,
                            value: saved.otlp_traces_url.0.clone(),
                            source: running.otlp_traces_source.flatten(),
                        },
                        Endpoint {
                            key: "otlpMetricsUrl",
                            label: "Metrics endpoint",
                            signal: OtlpSignal::Metrics,
                            value: saved.otlp_metrics_url.0.clone(),
                            source: running.otlp_metrics_source.flatten(),
                        },
                        Endpoint {
                            key: "otlpLogsUrl",
                            label: "Logs endpoint",
                            signal: OtlpSignal::Logs,
                            value: saved.otlp_logs_url.0.clone(),
                            source: running.otlp_logs_source.flatten(),
                        },
                    ],
                ))
            },
            move |configuration| match configuration {
                Some((can_check, endpoints)) => form(context, bound, saving, can_check, endpoints),
                None => note("Choose one environment to configure its telemetry exports.")
                    .into_element(),
            },
        ),
    )
}

fn form(
    context: SettingsContext,
    bound: Stored<BoundSettingsSession>,
    Saving { pending, status }: Saving,
    can_check: bool,
    endpoints: [Endpoint; 3],
) -> AnyElement {
    let tasks = TaskOwner::here();
    let can_edit = move || bound.with(|bound| bound.offers(Scope::SettingsWrite));
    let mut drafts = Vec::new();
    let mut content = view().app_class(tw("flex flex-col gap-3 p-4")).child(
        note("Send traces, metrics, and logs to an OTLP HTTP receiver. Restart the server to apply. Environment variables override these settings.")
    );
    for endpoint in endpoints {
        let override_label = match endpoint.source {
            Some(OtlpEndpointSource::Environment) => Some("Set by environment"),
            Some(OtlpEndpointSource::Bootstrap) => Some("Set by desktop"),
            _ => None,
        };
        let mut row = view()
            .app_class(tw("flex flex-col gap-1.5"))
            .child(text(t(endpoint.label)).app_class(tw("text-sm font-medium")));
        if let Some(label) = override_label {
            content = content.child(row.child(note(label)));
            continue;
        }
        if !can_edit() {
            let label = if endpoint.value.is_empty() {
                "Not configured"
            } else {
                "Configured"
            };
            content = content.child(row.child(note(label)));
            continue;
        }
        let editable = signal(endpoint.value.clone());
        // Previously configured endpoints may carry credentials. Display a replacement field.
        // Preserve the configured value until a replacement is provided or the user clears it.
        let draft = signal(String::new());
        let status = signal("");
        let checking = signal(false);
        let field = crate::ui::input::editable_input()
            .label(t(endpoint.label))
            .placeholder(if endpoint.value.is_empty() {
                t("https://collector.example.com/v1/")
            } else {
                t("Configured endpoint")
            })
            .value(move || draft.get())
            .on_change(move |value: &str| {
                draft.set(value.to_owned());
                status.set("");
            })
            .disabled(move || !can_edit() || pending.get() || checking.get())
            .app_class(tw(
                "h-8 w-full rounded-lg border border-input bg-background px-3 text-sm",
            ));
        row = row.child(field);
        let clear = signal(false);
        if !endpoint.value.is_empty() {
            row = row.child(action(
                "Clear endpoint",
                move || pending.get() || !can_edit(),
                move || {
                    draft.set(String::new());
                    clear.set(true);
                    status.set("Endpoint will be cleared on save.");
                },
            ));
        }
        if can_check {
            let signal = endpoint.signal;
            row = row.child(action(
                "Check endpoint",
                move || {
                    !can_edit()
                        || checking.get()
                        || !valid_url(draft.with(|value| value.trim().to_owned()).as_str())
                },
                move || {
                    let url = draft.with_untracked(|value| value.trim().to_owned());
                    if !can_edit() || checking.get_untracked() || !valid_url(&url) {
                        return;
                    }
                    let bound = bound.get();
                    checking.set(true);
                    status.set("Checking endpoint…");
                    tasks.spawn(async move {
                        let result = bound
                            .send::<WsServerCheckOtlpEndpointRpc>(OtlpEndpointCheckInput {
                                signal,
                                url: url.into(),
                            })
                            .await;
                        status.set(match result {
                            Ok(OtlpEndpointCheckResult::Accepted(_)) => "Connected.",
                            Ok(OtlpEndpointCheckResult::Rejected(_)) => {
                                "Receiver rejected the check."
                            }
                            Ok(OtlpEndpointCheckResult::Unreachable(_)) => {
                                "Receiver is unreachable."
                            }
                            Err(ClientError::SessionChanged) => {
                                toast::show_session_refusal();
                                ""
                            }
                            Err(_) => "Could not check the endpoint.",
                        });
                        checking.set(false);
                    });
                },
            ));
        }
        drafts.push((endpoint.key, editable, draft, clear));
        content = content.child(
            row.child(text(move || t(status.get())).app_class(tw("text-xs text-muted-foreground"))),
        );
    }

    let drafts = stored(drafts);
    let form_alive = signal(());
    let modified = move || {
        drafts.with(|drafts| {
            drafts.iter().all(|(_, _, draft, _)| {
                draft.with(|next| next.trim().is_empty() || valid_url(next.trim()))
            }) && drafts.iter().any(|(_, saved, draft, clear)| {
                let next = draft.get();
                if next.trim().is_empty() {
                    clear.get()
                } else {
                    next.trim() != saved.get()
                }
            })
        })
    };
    content
        .child(action(
            "Save export settings",
            move || !can_edit() || pending.get() || !modified(),
            move || {
                if !can_edit() || pending.get_untracked() || !modified() {
                    return;
                }
                let updates = drafts.with(|drafts| {
                    drafts
                        .iter()
                        .filter_map(|(key, saved, draft, clear)| {
                            let input = draft.get_untracked();
                            let next = input.trim();
                            if valid_url(next) && next != saved.get_untracked() {
                                Some(((*key).to_owned(), Value::String(next.to_owned())))
                            } else if clear.get_untracked() && next.is_empty() {
                                Some(((*key).to_owned(), Value::String(String::new())))
                            } else {
                                None
                            }
                        })
                        .collect::<serde_json::Map<_, _>>()
                });
                if updates.is_empty() {
                    return;
                }
                let patch = json!({"observability": updates});
                pending.set(true);
                status.set("");
                let bound = bound.get();
                context.spawn(async move {
                    let result = bound.update_settings(patch).await;
                    let interrupted = result
                        .as_ref()
                        .err()
                        .is_some_and(toast::report_interrupted_write);
                    if !pending.try_set(false) {
                        return;
                    }
                    let _ = status.try_set(match &result {
                        Ok(()) => "Saved. Restart the server to apply.",
                        Err(_) if interrupted => "",
                        Err(_) => "Could not save export settings.",
                    });
                    // A rebuilt form already shows the saved values.
                    if result.is_ok() && form_alive.try_get().is_some() {
                        // Copied out first: each write re-runs `modified`, which borrows the list.
                        for (_, saved, draft, clear) in drafts.with(|drafts| drafts.clone()) {
                            let next = draft.with_untracked(|text| text.trim().to_owned());
                            if !next.is_empty() {
                                saved.set(next);
                            } else if clear.get_untracked() {
                                saved.set(String::new());
                            }
                            draft.set(String::new());
                            clear.set(false);
                        }
                    }
                });
            },
        ))
        .child(text(move || t(status.get())).app_class(tw("text-xs text-muted-foreground")))
        .into_element()
}

fn valid_url(url: &str) -> bool {
    url.strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .is_some_and(|rest| {
            !rest.is_empty() && !rest.starts_with('/') && !rest.chars().any(char::is_whitespace)
        })
}
