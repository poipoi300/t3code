use super::*;

#[derive(Clone, Default, PartialEq)]
struct TitleLookups {
    generation: u64,
    titles: Option<OrchestrationV2ThreadTitles>,
}

impl TitleLookups {
    fn begin(&mut self) {
        self.generation += 1;
        self.titles = None;
    }

    fn finish(&mut self, generation: u64, titles: Option<OrchestrationV2ThreadTitles>) {
        if self.generation == generation {
            self.titles = titles;
        }
    }

    fn update_row(&self, row: &mut RelatedThread) -> bool {
        if row.lookup
            && let Some(titles) = &self.titles
        {
            if let Some(title) = titles.get(&row.target.thread) {
                row.title.clone_from(title);
            } else {
                return matches!(row.kind, Relation::Agent | Relation::ParentAgent);
            }
        }
        true
    }
}

pub(super) fn relationship_list<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    origin: BoundThread,
    host: PanelHost,
    active: Prop<bool>,
    lineage: Prop<bool>,
    side: Prop<bool>,
    present: Signal<bool>,
) -> AnyElement {
    let key = origin.key.clone();
    let actions = Actions::new(origin, active);
    let shell = rt().store.shell(key.environment.clone());
    let projection = rt().store.thread_state(key, |s| {
        s.map(|s| (s.session, s.status, s.sequence, s.generation))
    });
    let data = computed(move || {
        shell.with(|_| ());
        projection.with(|_| ());
        actions
            .origin
            .with(|bound| c.with(|client| bound.lineage(client)))
    });
    let ids = computed(move || {
        data.with(|d| {
            d.rows
                .iter()
                .filter(|r| r.lookup)
                .map(|r| r.target.thread.clone())
                .collect::<Vec<_>>()
        })
    });
    let titles = signal(TitleLookups::default());
    effect(move || {
        let ids = ids.get();
        titles.update(TitleLookups::begin);
        let token = titles.with_untracked(|lookup| lookup.generation);
        if !ids.is_empty() {
            let client = c.get();
            let bound = actions.origin.get();
            crate::runtime::tasks::watch(async move {
                let result = bound.titles(&client, ids).await;
                if actions.current(&client) {
                    titles.update(|lookup| lookup.finish(token, result.ok()));
                }
            });
        }
    });
    let visible = computed(move || {
        let mut data = data.get();
        titles.with(|titles| {
            data.rows.retain_mut(|row| {
                if row.kind == Relation::SideChat {
                    if !side.get() {
                        return false;
                    }
                } else if !lineage.get() {
                    return false;
                }
                titles.update_row(row)
            })
        });
        data
    });
    effect(move || present.set(visible.with(|d| !d.rows.is_empty())));
    cleanup(move || {
        let _ = present.try_set(false);
    });
    let expanded = signal(false);
    let related_limit = signal(6usize);
    let active_limit = signal(6usize);
    let previous_limit = signal(6usize);
    let side_limit = signal(6usize);

    dynamic(move || {
        let data = visible.get();
        let show_lineage = lineage.get()
            && (data.rows.iter().any(|r| r.kind != Relation::SideChat)
                || data.can_detach && !data.rows.is_empty());
        let scope = actions;
        let mut panel = view().app_class(tw("flex flex-col px-2"));
        if show_lineage {
            let running = data
                .rows
                .iter()
                .filter(|r| {
                    matches!(r.kind, Relation::Agent | Relation::RemoteAgent)
                        && r.status == Some("running")
                })
                .count();
            panel = panel.child(text(heading(
                "Lineage",
                "Lineage · {count} running",
                running,
            )));
            if data.can_detach {
                use crate::ui::menu::{menu, menu_item, menu_popup_with};
                panel = panel.child(menu(
                    nsh_base::button()
                        .accessibility_label(t("More thread actions"))
                        .disabled(move || scope.busy.get())
                        .child(icon_with_class(Icon::Ellipsis, "size-4")),
                    Default::default(),
                    menu_popup_with(move || {
                        menu_item(
                            t("Disconnect agent session"),
                            Default::default(),
                            text(t("Disconnect agent session")),
                            move || {
                                scope.run(
                                    c,
                                    "Could not disconnect agent session",
                                    move |client, origin| async move {
                                        origin.detach(&client, || scope.selected()).await
                                    },
                                );
                            },
                        )
                    }),
                ));
            }
            let (agents, related): (Vec<_>, Vec<_>) = data
                .rows
                .iter()
                .filter(|r| {
                    !r.previous && !matches!(r.kind, Relation::SideChat | Relation::DelegatedFrom)
                })
                .partition(|r| matches!(r.kind, Relation::Agent | Relation::RemoteAgent));
            for row in data
                .rows
                .iter()
                .filter(|r| r.kind == Relation::DelegatedFrom)
            {
                panel = panel.child(relation_row(c, scope, host, row.clone()));
            }
            for row in related.iter().copied().take(related_limit.get()) {
                panel = panel.child(relation_row(c, scope, host, row.clone()));
                if data.merge_target.as_ref() == Some(&row.target.thread)
                    && row.kind == Relation::Parent
                {
                    let parent = row.target.thread.clone();
                    let run = data.merge.as_ref().map(|(_, run)| run.clone());
                    let enabled = run.is_some();
                    let title = (row.title != parent.0).then(|| row.title.clone());
                    let label = title.as_ref().map_or_else(
                        || t("Merge back to source conversation"),
                        |name| {
                            tr(
                                "Merge back to {title}",
                                &[("title", Value::Text(name.clone()))],
                            )
                        },
                    );
                    let hint = if !enabled {
                        t("Complete a run in this fork before merging it back")
                    } else {
                        title.map_or_else(
                            || t("Merge this conversation back into its source"),
                            |name| {
                                tr(
                                    "Merge this conversation back into {title}",
                                    &[("title", Value::Text(name))],
                                )
                            },
                        )
                    };
                    let button = control(
                        label,
                        Icon::CornerLeftUp,
                        move || scope.busy.get() || !enabled,
                        move || {
                            let Some(run) = run.clone() else { return };
                            let target = parent.clone();
                            scope.run(
                                c,
                                "Could not merge back",
                                move |client, source| async move {
                                    source
                                        .merge(
                                            &client,
                                            scope.selected().as_ref(),
                                            &source,
                                            &target,
                                            &run,
                                        )
                                        .await?;
                                    if scope.current(&client)
                                        && let Some(nav) = scope.nav
                                    {
                                        nav.open(Route::Thread(ThreadKey {
                                            environment: source.key.environment,
                                            thread: target,
                                        }));
                                    }
                                    Ok(())
                                },
                            );
                        },
                    );
                    panel = panel.child(
                        view()
                            .tooltip(tooltip(
                                tooltip_create_handle(),
                                TooltipOptions::default(),
                                text(hint),
                            ))
                            .child(button),
                    );
                }
            }
            panel = panel.child(show_more(related.len(), related_limit));
            for row in agents.iter().copied().take(active_limit.get()) {
                panel = panel.child(relation_row(c, scope, host, row.clone()));
            }
            panel = panel.child(show_more(agents.len(), active_limit));
            if data.rows.iter().any(|r| r.previous) {
                panel = panel.child(control(
                    t("Previous agents"),
                    Icon::ChevronDown,
                    || false,
                    move || expanded.update(|v| *v = !*v),
                ));
                if expanded.get() {
                    let previous: Vec<_> = data.rows.iter().filter(|r| r.previous).collect();
                    for row in previous.iter().copied().take(previous_limit.get()) {
                        panel = panel.child(relation_row(c, scope, host, row.clone()));
                    }
                    panel = panel.child(show_more(previous.len(), previous_limit));
                }
            }
        }
        if data.rows.iter().any(|r| r.kind == Relation::SideChat) {
            let running = data
                .rows
                .iter()
                .filter(|r| r.kind == Relation::SideChat && r.status == Some("running"))
                .count();
            panel = panel.child(text(heading(
                "Side chats",
                "Side chats · {count} running",
                running,
            )));
            let chats: Vec<_> = data
                .rows
                .into_iter()
                .filter(|r| r.kind == Relation::SideChat)
                .collect();
            let count = chats.len();
            for row in chats.into_iter().take(side_limit.get()) {
                panel = panel.child(relation_row(c, scope, host, row));
            }
            panel = panel.child(show_more(count, side_limit));
        }
        panel
    })
    .into_element()
}

fn show_more(count: usize, limit: Signal<usize>) -> Option<impl IntoElement> {
    let hidden = count.saturating_sub(limit.get());
    (hidden > 0).then(|| {
        control(
            tr(
                "Show {count} more",
                &[("count", Value::from(hidden.min(12) as u32))],
            ),
            Icon::Plus,
            || false,
            move || limit.update(|n| *n += 12),
        )
    })
}

fn heading(label: &str, running_label: &str, running: usize) -> String {
    if running == 0 {
        t(label)
    } else {
        tr(running_label, &[("count", Value::from(running as u32))])
    }
}

fn status_label(status: Option<&str>) -> &'static str {
    match status {
        Some("preparing" | "starting") => "Starting",
        Some("running") => "Running",
        Some("pending" | "queued") => "Queued",
        Some("waiting") => "Waiting",
        Some("completed") => "Done",
        Some("failed") => "Failed",
        Some("cancelled" | "interrupted") => "Stopped",
        Some("rolled_back") => "Reverted",
        Some("resolved_native") => "Resolved (native)",
        Some("resolved_portable") => "Resolved (portable)",
        Some("consumed") => "Consumed",
        Some("superseded") => "Superseded",
        Some("idle") => "Idle",
        _ => "Unknown",
    }
}

fn relation_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    host: PanelHost,
    row: RelatedThread,
) -> AnyElement {
    let glyph = match row.kind {
        Relation::SideChat => Icon::MessagesSquare,
        Relation::Parent | Relation::DelegatedFrom => Icon::CornerLeftUp,
        Relation::Fork => Icon::GitFork,
        Relation::Transfer => Icon::ArrowRight,
        _ => Icon::Bot,
    };
    let dest = BoundThread::capture(&c.get(), row.target.clone());
    rt().environments_signal().with(|_| ());
    let hint = match row.kind {
        Relation::RemoteAgent => tr(
            if dest.is_some() {
                "Open on {machine}"
            } else {
                "Runs on {machine}. Connect to it to open the thread there."
            },
            &[(
                "machine",
                Value::Text(row.machine.clone().unwrap_or_default()),
            )],
        ),
        Relation::DelegatedFrom if dest.is_none() => {
            t("Delegated from a linked environment. Connect to it to open the parent thread.")
        }
        Relation::DelegatedFrom => tr(
            "Open parent agent on {machine}",
            &[(
                "machine",
                Value::Text(
                    rt().environments()
                        .into_iter()
                        .find(|e| e.id == row.target.environment)
                        .map(|e| e.label)
                        .unwrap_or_default(),
                ),
            )],
        ),
        Relation::SideChat => t("Open side chat in this chat"),
        Relation::Parent => t("Open parent thread in this chat"),
        Relation::Fork => t("Open fork in this chat"),
        Relation::Transfer => t("Open context transfer in this chat"),
        Relation::ParentAgent => t("Open parent agent in this chat"),
        Relation::Agent => t("Open subagent in this chat"),
    };
    let current_title = dest
        .as_ref()
        .filter(|_| row.kind == Relation::DelegatedFrom)
        .and_then(|parent| {
            rt().store
                .shell_state(parent.key.environment.clone(), |state| {
                    state.map(|s| (s.session, s.status, s.generation))
                })
                .get();
            parent.title(&c.get())
        });
    let label = current_title.unwrap_or_else(|| row.title.clone());
    let tooltip_text = format!("{label}\n{hint}");
    let disabled = dest.is_none();
    let mark = row
        .driver
        .as_deref()
        .map(|driver| crate::ui::icon::provider_icon(driver, driver, "size-4").into_element())
        .unwrap_or_else(|| icon_with_class(glyph, "size-4").into_element());
    let has_status = row.status.is_some();
    let tone = match row.status {
        Some("running" | "pending" | "waiting") => "bg-info",
        Some("failed") => "bg-destructive",
        Some("completed") => "bg-success",
        _ => "bg-muted-foreground",
    };
    let dot = view().app_class(tw(&crate::theme::cn([
        Some("absolute -bottom-1 -right-1 size-2 rounded-full border border-card"),
        Some(tone),
    ])));
    let trailing = row
        .machine
        .as_ref()
        .map(|label| tr("on {machine}", &[("machine", Value::Text(label.clone()))]));
    let status = row.status.map(|_| t(status_label(row.status)));
    let row = stored(row);
    let press = move || {
        let row = row.get();
        let Some(destination) = dest.clone() else {
            return;
        };
        actions.run(
            c,
            "Could not open the parent thread",
            move |client, origin| async move {
                let valid = || {
                    actions.current(&client)
                        && destination.current(&client, Some(&row.target))
                        && origin
                            .lineage(&client)
                            .rows
                            .iter()
                            .any(|r| r.target == row.target && r.kind == row.kind)
                };
                if !valid() {
                    return Err(ClientError::SessionChanged);
                }
                if row.kind == Relation::DelegatedFrom {
                    let titles = destination
                        .titles(&client, vec![row.target.thread.clone()])
                        .await;
                    if !valid() {
                        return if actions.selected().is_some() {
                            Err(ClientError::SessionChanged)
                        } else {
                            Ok(())
                        };
                    }
                    if !titles?.contains_key(&row.target.thread) {
                        notice("The parent thread was deleted", Variant::Info, None);
                        return Ok(());
                    }
                }
                if row.kind == Relation::SideChat {
                    open(host, &origin.key, row.target.thread);
                } else if let Some(nav) = actions.nav {
                    nav.open(Route::Thread(row.target));
                }
                Ok(())
            },
        );
    };
    let button = nsh_base::button()
        .accessibility_label(SharedString::from(label.clone()))
        .disabled(move || disabled || actions.busy.get())
        .app_class(tw("flex min-w-0 flex-row items-center gap-2 rounded-lg px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(view().app_class(tw("relative size-4 shrink-0")).child(mark).child(has_status.then_some(dot)))
        .child(text(SharedString::from(label)).app_class(tw("min-w-0 flex-1 truncate text-sm")))
        .child(trailing.map(|s|text(SharedString::from(s)).app_class(tw("max-w-1/2 truncate text-xs"))))
        .child(status.map(|s|text(SharedString::from(s)).app_class(tw("shrink-0 text-xs"))))
        .on_press(press);
    view()
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions::default(),
            text(SharedString::from(tooltip_text)),
        ))
        .child(button)
        .into_element()
}

#[cfg(test)]
mod lookup_tests {
    use super::*;

    #[test]
    fn a_late_title_reply_cannot_hide_new_rows_and_missing_parent_agents_remain() {
        let mut lookup = TitleLookups::default();
        let mut row = RelatedThread {
            target: ThreadKey {
                environment: t3_client::types::EnvironmentId("env".into()),
                thread: ThreadId("second".into()),
            },
            title: "Fallback".into(),
            kind: Relation::Fork,
            status: None,
            previous: false,
            machine: None,
            lookup: true,
            driver: None,
        };
        lookup.begin();
        lookup.finish(lookup.generation, Some(Default::default()));
        assert!(!lookup.update_row(&mut row));
        lookup.begin();
        let old = lookup.generation;
        assert!(
            lookup.update_row(&mut row),
            "pending lookup must clear prior missing IDs"
        );
        lookup.begin();
        lookup.finish(
            lookup.generation,
            Some(
                [(row.target.thread.clone(), "New title".into())]
                    .into_iter()
                    .collect(),
            ),
        );
        lookup.finish(old, Some(Default::default()));
        assert!(lookup.update_row(&mut row));
        assert_eq!(row.title, "New title");
        row.kind = Relation::ParentAgent;
        lookup.finish(lookup.generation, Some(Default::default()));
        assert!(
            lookup.update_row(&mut row),
            "missing parent-agent title keeps the row"
        );
    }
}
