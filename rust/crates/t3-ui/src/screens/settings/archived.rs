//! Archived threads across the settings scope.

use std::collections::BTreeSet;

use nsh_core::prelude::*;
use t3_client::{
    services::{resources::Resource, settings::scope::settings_scope_environment_labels},
    thread_views::threads::archived::{ArchivedSettings, archived_groups},
    types::{EnvironmentId, ThreadKey},
};
use t3_contracts::orchestration_v2::OrchestrationV2ThreadShell;

use super::{
    scheduled_tasks::{Services, action_error, observe},
    shell::{
        SettingsContext, SettingsRowProps, region, settings_page_container, settings_row,
        settings_section, use_settings,
    },
};
use crate::{
    i18n::{Text, t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
        menu::{self, ItemOptions, MenuOptions, Variant},
    },
};

pub fn screen() -> AnyElement {
    let context = use_settings();
    let Some(services) = use_context::<Services>() else {
        return settings_page_container(empty(
            "No archived threads",
            "Archived threads will appear here.",
        ))
        .into_element();
    };
    let service = stored(services);
    let pending = signal(BTreeSet::new());
    let body = region(
        move || {
            context
                .view()
                .map(|view| view.scope.environment_ids.clone())
                .unwrap_or_default()
        },
        move |environments| {
            let queries: Vec<_> = environments
                .into_iter()
                .map(|environment| {
                    let lease = service.with(|service| service.0.archived(&environment));
                    let state = observe(
                        context,
                        service,
                        &environment,
                        lease,
                        Resource::settled_snapshot_for_session,
                    );
                    (environment, state)
                })
                .collect();
            let queries = stored(queries);
            region(
                move || {
                    context.revision();
                    let view = context.view()?;
                    let mut queries = queries.with(|queries| {
                        queries
                            .iter()
                            .map(|(id, query)| {
                                let mut state = query.get();
                                state.loading |= state.value.is_none() && state.error.is_none();
                                (id.clone(), state)
                            })
                            .collect::<Vec<_>>()
                    });
                    queries.sort_by(|(a, _), (b, _)| a.cmp(b));
                    let store = service.with(|service| service.0.store());
                    Some((
                        archived_groups(&view, &queries, &store),
                        view.all_environments.clone(),
                    ))
                },
                move |state| {
                    let Some((
                        ArchivedSettings {
                            groups,
                            loading,
                            error,
                            multiple_environments,
                        },
                        environments,
                    )) = state
                    else {
                        return empty("No archived threads", "Archived threads will appear here.");
                    };
                    let status = if let Some(error) = error {
                        Some(empty(
                            "Could not load archived threads",
                            Text::content(error),
                        ))
                    } else if loading {
                        Some(empty(
                            "Loading archived threads",
                            "Checking connected environments.",
                        ))
                    } else {
                        groups.is_empty().then(|| {
                            empty("No archived threads", "Archived threads will appear here.")
                        })
                    };
                    let mut body = view().app_class(tw("flex flex-col gap-6"));
                    let has_status = status.is_some();
                    body = body.child(status);
                    for (index, group) in groups.into_iter().enumerate() {
                        let mut rows = view();
                        for (index, (environment, row)) in group.threads.into_iter().enumerate() {
                            let label = multiple_environments.then(|| {
                                environments
                                    .iter()
                                    .find(|entry| entry.environment_id == environment)
                                    .map_or_else(
                                        || environment.0.clone(),
                                        |entry| {
                                            let (primary, secondary) =
                                                settings_scope_environment_labels(
                                                    entry,
                                                    &environments,
                                                );
                                            if secondary.is_empty() {
                                                primary
                                            } else {
                                                format!("{primary} ({secondary})")
                                            }
                                        },
                                    )
                            });
                            rows = rows.child(thread_row(
                                context,
                                service,
                                pending,
                                environment,
                                row,
                                label,
                                index == 0,
                            ));
                        }
                        body = body.child(settings_section(
                            if index == 0 && !has_status {
                                "archive"
                            } else {
                                ""
                            },
                            Text::content(group.title),
                            rows,
                        ));
                    }
                    body.into_element()
                },
            )
        },
    );
    settings_page_container(body).into_element()
}

fn empty(title: &'static str, description: impl Into<Text>) -> AnyElement {
    let description = description.into();
    settings_section(
        "archive",
        Text::from("Archive"),
        settings_row(
            SettingsRowProps::titled("", Text::from(title))
                .description(move || description.clone())
                .first(),
        ),
    )
    .into_element()
}

fn thread_row(
    context: SettingsContext,
    service: Stored<Services>,
    pending: Signal<BTreeSet<ThreadKey>>,
    environment: EnvironmentId,
    row: OrchestrationV2ThreadShell,
    machine: Option<String>,
    first: bool,
) -> impl IntoElement {
    let key = stored(ThreadKey {
        environment,
        thread: row.id.clone(),
    });
    let title = stored(row.title.clone());
    let archived = row.archived_at.unwrap_or_else(|| row.created_at.clone()).0;
    let created = row.created_at.0;
    let description = move || {
        let now = nsh_core::time::unix_ms() as i64;
        let date = |value: &str| crate::screens::sidebar::row::relative_label(value, now);
        let relative = tr(
            "Archived {archived} · Created {created}",
            &[
                ("archived", t3_i18n::Value::Text(date(&archived))),
                ("created", t3_i18n::Value::Text(date(&created))),
            ],
        );
        Text::content(
            machine
                .as_ref()
                .map_or(relative.clone(), |name| format!("{name} · {relative}")),
        )
    };
    let act = move |delete| {
        let key = key.get();
        if pending.with_untracked(|pending| pending.contains(&key)) {
            return;
        }
        pending.update(|pending| {
            pending.insert(key.clone());
        });
        let call = service.with(|service| service.0.archive_action(key.clone(), delete));
        context.spawn(async move {
            let outcome = call.await;
            if let Some(mut keys) = pending.try_get() {
                keys.remove(&key);
                pending.try_set(keys);
            }
            action_error(
                if delete {
                    "Failed to delete thread"
                } else {
                    "Failed to unarchive thread"
                },
                outcome,
            );
        });
    };
    let disabled = move || {
        context.revision();
        key.with(|key| {
            pending.with(|pending| pending.contains(key))
                || !service.with(|service| service.0.can_manage_archive(key))
        })
    };
    let control = move || {
        view()
            .app_class(tw("flex flex-row gap-2"))
            .child(button(
                ButtonContent::Icon {
                    icon: Icon::ArchiveRestore,
                    label: format!("{} {}", t("Unarchive"), title.get()),
                },
                ButtonVariant::Outline,
                ButtonSize::IconSm,
                disabled,
                move || act(false),
            ))
            .child(button(
                ButtonContent::Icon {
                    icon: Icon::Trash2,
                    label: format!("{} {}", t("Delete"), title.get()),
                },
                ButtonVariant::DestructiveOutline,
                ButtonSize::IconSm,
                disabled,
                move || act(true),
            ))
    };
    let props = SettingsRowProps::titled("", Text::content(row.title))
        .description(description)
        .control(control);
    menu::context_menu(
        view()
            .role(AccessibilityRole::Group)
            .label(title.get())
            .focusable(true)
            .focus_visible(|style| {
                style
                    .ring(px(2.0))
                    .ring_inset()
                    .ring_color(move || crate::theme::palette().ring)
            })
            .child(settings_row(if first { props.first() } else { props })),
        MenuOptions::default(),
        disabled,
        menu::menu_popup_with(move || {
            let binding =
                stored(key.with(|key| service.with(|service| service.0.archive_binding(key))));
            let select = move |delete| {
                let current =
                    key.with(|key| service.with(|service| service.0.archive_binding(key)));
                if current.is_none() || current != binding.get() {
                    crate::ui::toast::report_session_refusal(
                        &t3_client::ClientError::SessionChanged,
                    );
                    return;
                }
                act(delete);
            };
            view()
                .child(archive_menu_item(
                    "Unarchive",
                    Icon::ArchiveRestore,
                    Variant::Default,
                    move || select(false),
                ))
                .child(archive_menu_item(
                    "Delete",
                    Icon::Trash2,
                    Variant::Destructive,
                    move || select(true),
                ))
        }),
    )
}

fn archive_menu_item(
    label: &'static str,
    icon: Icon,
    variant: Variant,
    select: impl Fn() + 'static,
) -> impl IntoElement {
    let label = t(label);
    menu::menu_item(
        label.clone(),
        ItemOptions {
            variant,
            ..Default::default()
        },
        view()
            .app_class(tw("flex items-center gap-2"))
            .child(menu::menu_item_icon(icon, variant))
            .child(menu::menu_item_label(label)),
        select,
    )
}
