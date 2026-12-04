use super::*;
use crate::{
    screens::thread::subagents::relationship_subagent_card, ui::popover::thread_details_hover_card,
};
use std::collections::{BTreeMap, BTreeSet};
use t3_client::composition::lineage::Lineage;
use t3_client::thread_views::{
    threads::{
        subagent_display::format_subagent_display_title,
        subagent_runtime::{
            RuntimeSubagent, RuntimeSubagentKind, WorkflowPhase, WorkflowPhaseState,
            derive_workflow_groups,
        },
    },
    timeline_events::AgentTiming,
};
use t3_contracts::{
    base_schemas::NodeId,
    orchestration_v2::{OrchestrationV2Subagent, OrchestrationV2TurnItemStatus as Status},
};

#[derive(Clone, Copy)]
struct RowControls {
    workflow_open: Signal<BTreeSet<NodeId>>,
    phase_open: Signal<BTreeMap<(NodeId, u64), bool>>,
    stopping: Signal<Option<t3_client::composition::lineage::LineageStop>>,
}

impl RowControls {
    fn new() -> Self {
        Self {
            workflow_open: signal(BTreeSet::new()),
            phase_open: signal(BTreeMap::new()),
            stopping: signal(None),
        }
    }
}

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
        rt().store.track_environments();
        rt().environments_signal().with(|_| ());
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
    let controls = RowControls::new();
    let related_limit = signal(6usize);
    let active_limit = signal(6usize);
    let previous_limit = signal(6usize);
    let side_limit = signal(6usize);

    let show_lineage = computed(move || {
        lineage.get()
            && visible.with(|data| {
                data.rows.iter().any(|row| row.kind != Relation::SideChat)
                    || data.can_detach && !data.rows.is_empty()
            })
    });
    let track_projection = move || projection.with(|_| ());
    let active_rows = computed(move || {
        visible.with(|data| {
            data.rows
                .iter()
                .filter(|row| {
                    !row.previous && matches!(row.kind, Relation::Agent | Relation::RemoteAgent)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let previous_rows = computed(move || {
        visible.with(|data| {
            data.rows
                .iter()
                .filter(|row| row.previous)
                .cloned()
                .collect::<Vec<_>>()
        })
    });

    view()
        .app_class(tw("flex flex-col px-2"))
        .child(when(
            move || show_lineage.get(),
            move || {
                view()
                    .child(dynamic(move || {
                        let data = visible.get();
                        let scope = actions;
                        let mut panel = view();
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
                                                    origin
                                                        .detach(&client, || scope.selected())
                                                        .await
                                                },
                                            );
                                        },
                                    )
                                }),
                            ));
                        }
                        let related = data
                            .rows
                            .iter()
                            .filter(|row| {
                                !row.previous
                                    && !matches!(
                                        row.kind,
                                        Relation::SideChat
                                            | Relation::DelegatedFrom
                                            | Relation::Agent
                                            | Relation::RemoteAgent
                                    )
                            })
                            .collect::<Vec<_>>();
                        for row in data
                            .rows
                            .iter()
                            .filter(|r| r.kind == Relation::DelegatedFrom)
                        {
                            panel = panel.child(plain_relation_row(c, scope, host, row.clone()));
                        }
                        for row in related.iter().copied().take(related_limit.get()) {
                            panel = panel.child(plain_relation_row(c, scope, host, row.clone()));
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

                        panel
                    }))
                    .child(each(
                        move || {
                            active_rows.with(|rows| {
                                rows.iter()
                                    .take(active_limit.get())
                                    .cloned()
                                    .collect::<Vec<_>>()
                            })
                        },
                        |row: &RelatedThread| {
                            (
                                row.target.environment.0.clone(),
                                row.target.thread.0.clone(),
                                row.kind as u8,
                            )
                        },
                        move |row, _| {
                            agent_row(c, actions, host, row, visible, controls, track_projection)
                        },
                    ))
                    .child(dynamic(move || {
                        show_more(active_rows.with(Vec::len), active_limit)
                    }))
                    .child(when(
                        move || previous_rows.with(|rows| !rows.is_empty()),
                        move || {
                            control(
                                t("Previous agents"),
                                Icon::ChevronDown,
                                || false,
                                move || expanded.update(|value| *value = !*value),
                            )
                        },
                    ))
                    .child(when(
                        move || expanded.get(),
                        move || {
                            view()
                                .child(each(
                                    move || {
                                        previous_rows.with(|rows| {
                                            rows.iter()
                                                .take(previous_limit.get())
                                                .cloned()
                                                .collect::<Vec<_>>()
                                        })
                                    },
                                    |row: &RelatedThread| {
                                        (
                                            row.target.environment.0.clone(),
                                            row.target.thread.0.clone(),
                                            row.kind as u8,
                                        )
                                    },
                                    move |row, _| {
                                        agent_row(
                                            c,
                                            actions,
                                            host,
                                            row,
                                            visible,
                                            controls,
                                            track_projection,
                                        )
                                    },
                                ))
                                .child(dynamic(move || {
                                    show_more(previous_rows.with(Vec::len), previous_limit)
                                }))
                        },
                    ))
            },
        ))
        .child(dynamic(move || {
            let data = visible.get();
            let mut panel = view();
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
                    panel = panel.child(plain_relation_row(c, actions, host, row));
                }
                panel = panel.child(show_more(count, side_limit));
            }

            panel
        }))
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

fn relationship_status_dot(status: &str) -> View {
    let tone = match status {
        "running" | "pending" | "waiting" => "bg-info",
        "failed" => "bg-destructive",
        "completed" => "bg-success",
        _ => "bg-muted-foreground",
    };
    view().accessible(false).app_class(tw(&crate::theme::cn([
        Some("absolute -bottom-1 -right-1 size-2 rounded-full border border-card"),
        Some(tone),
    ])))
}

fn plain_relation_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    host: PanelHost,
    row: RelatedThread,
) -> AnyElement {
    relation_row(c, actions, host, computed(move || row.clone()), None)
}

type AgentCard = (
    Memo<Option<RuntimeSubagent>>,
    Memo<Option<Rc<OrchestrationV2Subagent>>>,
);

fn relation_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    host: PanelHost,
    row: Memo<RelatedThread>,
    agent: Option<AgentCard>,
) -> AnyElement {
    let dest = computed(move || {
        rt().environments_signal().with(|_| ());
        BoundThread::capture(&c.get(), row.with(|row| row.target.clone()))
    });
    let hint = move || {
        row.with(|row| match row.kind {
            Relation::RemoteAgent => tr(
                if dest.with(Option::is_some) {
                    "Open on {machine}"
                } else {
                    "Runs on {machine}. Connect to it to open the thread there."
                },
                &[(
                    "machine",
                    Value::Text(row.machine.clone().unwrap_or_default()),
                )],
            ),
            Relation::DelegatedFrom if dest.with(Option::is_none) => {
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
        })
    };
    let label = computed(move || {
        let row = row.get();
        let current_title = dest
            .get()
            .filter(|_| row.kind == Relation::DelegatedFrom)
            .and_then(|parent| {
                rt().store
                    .shell_state(parent.key.environment.clone(), |state| {
                        state.map(|s| (s.session, s.status, s.generation))
                    })
                    .get();
                parent.title(&c.get())
            });
        current_title.unwrap_or_else(|| {
            if matches!(
                row.kind,
                Relation::Agent | Relation::ParentAgent | Relation::RemoteAgent
            ) {
                format_subagent_display_title(&row.title)
            } else {
                row.title
            }
        })
    });
    let driver = computed(move || row.with(|row| row.driver.clone()));
    let glyph = computed(move || {
        row.with(|row| match row.kind {
            Relation::SideChat => Icon::MessagesSquare,
            Relation::Parent | Relation::DelegatedFrom => Icon::CornerLeftUp,
            Relation::Fork => Icon::GitFork,
            Relation::Transfer => Icon::ArrowRight,
            _ => Icon::Bot,
        })
    });
    let status = computed(move || row.with(|row| row.status));
    let machine = computed(move || row.with(|row| row.machine.clone()));
    let press = move || {
        let row = row.get_untracked();
        let Some(destination) = dest.get_untracked() else {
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
        .accessibility_label(move || SharedString::from(label.get()))
        .disabled(move || dest.with(Option::is_none) || actions.busy.get())
        .app_class(tw("flex min-w-0 flex-row items-center gap-2 rounded-lg px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(view().app_class(tw("relative size-4 shrink-0"))
            .child(dynamic(move || {
                driver.get().map_or_else(
                    || icon_with_class(glyph.get(), "size-4").into_element(),
                    |driver| crate::ui::icon::provider_icon(&driver, &driver, "size-4").into_element(),
                )
            }))
            .child(dynamic(move || status.get().map(relationship_status_dot))))
        .child(text(move || SharedString::from(label.get())).app_class(tw("min-w-0 flex-1 truncate text-sm")))
        .child(dynamic(move || machine.get().map(|machine| {
            text(tr("on {machine}", &[("machine", Value::Text(machine))])).app_class(tw("max-w-1/2 truncate text-xs"))
        })))
        .child(dynamic(move || status.get().map(|value| {
            text(t(status_label(Some(value)))).app_class(tw("shrink-0 text-xs"))
        })))
        .on_press(press);
    if let Some((runtime, projected)) = agent {
        let parent = actions.origin.with(|origin| origin.key.clone());
        return thread_details_hover_card(button, Placement::Left, move || {
            relationship_subagent_card(parent.clone(), move || {
                Some((label.get(), runtime.get()?, projected.get()?))
            })
        })
        .into_element();
    }
    view()
        .tooltip(tooltip(
            tooltip_create_handle(),
            TooltipOptions::default(),
            text(move || SharedString::from(format!("{}\n{}", label.get(), hint()))),
        ))
        .child(button)
        .into_element()
}

fn agent_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    host: PanelHost,
    row: ReadSignal<RelatedThread>,
    data: Memo<Lineage>,
    controls: RowControls,
    track_projection: impl Fn() + Copy + 'static,
) -> AnyElement {
    let row = computed(move || row.get());
    let id = computed(move || row.with(|row| row.agent.clone()));
    let has_agent = computed(move || id.with(Option::is_some));
    let agent = computed(move || {
        let id = id.get()?;
        data.with(|data| data.agents.iter().find(|agent| agent.id == id.0).cloned())
    });
    let projected = computed(move || {
        track_projection();
        let id = id.get()?;
        actions
            .origin
            .with(|origin| c.with(|client| origin.lineage_agent(client, &id).map(Rc::new)))
    });
    let projected_present = computed(move || projected.with(Option::is_some));
    let label = computed(move || row.with(|row| format_subagent_display_title(&row.title)));
    let environment = row.with_untracked(|row| row.target.environment.clone());
    let clock_environment = environment.clone();
    let member_environment = environment.clone();
    let link = dynamic(move || {
        let card = (has_agent.get() && projected_present.get()).then_some((agent, projected));
        untracked(|| relation_row(c, actions, host, row, card))
    });
    let status = computed(move || row.with(|row| row.status));
    let elapsed = computed(move || {
        if status.get() == Some("failed") {
            return None;
        }
        agent.with(|agent| agent.as_ref().map(timing))
    });
    let workflow = computed(move || {
        agent.with(|agent| {
            agent
                .as_ref()
                .is_some_and(|agent| agent.kind == RuntimeSubagentKind::Workflow)
        })
    });
    let stop = computed(move || row.with(|row| row.stop.clone()));
    let can_stop = computed(move || {
        rt().environments_signal().with(|_| ());
        actions
            .origin
            .with(|origin| c.with(|client| origin.can_operate(client)))
    });
    let open = move || {
        id.with(|id| {
            id.as_ref()
                .is_some_and(|id| controls.workflow_open.with(|rows| rows.contains(id)))
        })
    };
    let groups = computed(move || {
        let id = id.get()?;
        if !workflow.get() {
            return None;
        }
        data.with(|data| {
            let groups = derive_workflow_groups(&data.agents, |time| {
                t3_client::time::epoch_ms(&time.0).unwrap_or_default()
            });
            let group = groups.into_iter().find(|group| group.workflow.id == id.0)?;
            let phases = group
                .phases
                .iter()
                .filter(|phase| !phase.members.is_empty())
                .map(|phase| PhaseRow {
                    index: phase.index,
                    title: phase.title.clone(),
                    running: phase.state == WorkflowPhaseState::Running,
                    status: phase_status(phase),
                    settled: phase.settled_count,
                    timing: phase_timing(phase),
                    members: phase
                        .members
                        .iter()
                        .map(|member| (*member).clone())
                        .collect(),
                })
                .collect();
            let members = group.unphased_members.into_iter().cloned().collect();
            Some((phases, members))
        })
    });
    view()
        .app_class(tw("flex min-w-0 flex-col"))
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center gap-1"))
                .child(view().app_class(tw("min-w-0 flex-1")).child(link))
                .child(dynamic(move || {
                    elapsed.get().map(|timing| {
                        crate::screens::thread::subagents::subagent_elapsed(
                            timing,
                            clock_environment.clone(),
                            true,
                        )
                    })
                }))
                .child(dynamic(move || {
                    let stop = stop.get();
                    let enabled = can_stop.get();
                    untracked(|| stop_button(c, actions, controls, stop, enabled, label))
                }))
                .child(when(
                    move || workflow.get(),
                    move || {
                        view()
                            .role(AccessibilityRole::Button)
                            .label(move || disclosure_label(open(), &label.get()))
                            .accessibility_state(move || nsh_core::AccessibilityState {
                                expanded: Some(open()),
                                ..Default::default()
                            })
                            .app_class(tw(
                                "size-7 shrink-0 rounded-md hover:bg-accent focus-visible:ring-2",
                            ))
                            .child(icon_with_class(Icon::ChevronDown, "size-4"))
                            .on_press(move || {
                                if let Some(id) = id.get_untracked() {
                                    controls.workflow_open.update(|rows| {
                                        if !rows.remove(&id) {
                                            rows.insert(id);
                                        }
                                    });
                                }
                            })
                    },
                )),
        )
        .child(when(open, move || {
            let project = projected;
            let phase_environment = member_environment.clone();
            let member_environment = member_environment.clone();
            view()
                .app_class(tw("flex flex-col ps-6"))
                .child(when(
                    move || {
                        groups.with(|groups: &Option<(Vec<PhaseRow>, Vec<RuntimeSubagent>)>| {
                            groups.as_ref().is_some_and(|(phases, members)| {
                                phases.is_empty() && members.is_empty()
                            })
                        })
                    },
                    || {
                        text(t("No agents yet"))
                            .app_class(tw("px-2 py-1 text-xs text-muted-foreground"))
                    },
                ))
                .child(each(
                    move || {
                        groups.with(|groups| {
                            groups
                                .as_ref()
                                .map_or_else(Vec::new, |(phases, _)| phases.clone())
                        })
                    },
                    |phase: &PhaseRow| phase.index,
                    move |phase, _| {
                        phase_row(
                            c,
                            actions,
                            controls,
                            id,
                            phase_environment.clone(),
                            phase,
                            project,
                        )
                    },
                ))
                .child(each(
                    move || {
                        groups.with(|groups| {
                            groups
                                .as_ref()
                                .map_or_else(Vec::new, |(_, members)| members.clone())
                        })
                    },
                    |member: &RuntimeSubagent| member.id.clone(),
                    move |member, _| {
                        member_row(c, actions, member_environment.clone(), member, project)
                    },
                ))
        }))
        .into_element()
}

fn stop_button<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    controls: RowControls,
    row: Option<t3_client::composition::lineage::LineageStop>,
    enabled: bool,
    label: Memo<String>,
) -> Option<impl IntoElement> {
    let stop = row?;
    let workflow = stop.is_workflow();
    if !enabled && workflow {
        return None;
    }
    let same = stop.clone();
    let label = move || {
        SharedString::from(tr(
            if workflow {
                "Stop workflow {title}"
            } else {
                "Stop subagent {title}"
            },
            &[("title", Value::Text(label.get()))],
        ))
    };
    let hint = t(if workflow {
        "Stop entire workflow"
    } else {
        "Stop subagent"
    });
    let owner = actions;
    let stop_button = nsh_base::button()
        .accessibility_label(label)
        .disabled(move || !enabled || owner.busy.get())
        .app_class(tw(
            "size-7 shrink-0 rounded-md text-destructive hover:bg-accent focus-visible:ring-2",
        ))
        .child(dynamic(move || {
            if controls
                .stopping
                .with(|current| current.as_ref() == Some(&same))
            {
                crate::ui::skeleton::spinner(
                    crate::ui::skeleton::SpinnerSize::Xs,
                    crate::ui::skeleton::Tone::Muted,
                )
                .into_element()
            } else {
                icon_with_class(Icon::Square, "size-3 fill-current").into_element()
            }
        }))
        .on_press(move || {
            if !enabled || owner.busy.get_untracked() {
                return;
            }
            let stop = stop.clone();
            owner.run(
                c,
                if workflow {
                    "Could not stop workflow"
                } else {
                    "Could not stop subagent"
                },
                move |client, origin| async move {
                    controls.stopping.set(Some(stop.clone()));
                    let result = origin
                        .stop_lineage(&client, || owner.selected(), &stop)
                        .await;
                    controls.stopping.try_set(None);
                    result
                },
            );
        });
    Some(
        view()
            .tooltip(tooltip(
                tooltip_create_handle(),
                TooltipOptions::default(),
                text(hint),
            ))
            .child(stop_button),
    )
}

fn disclosure_label(open: bool, title: &str) -> SharedString {
    SharedString::from(tr(
        if open {
            "Collapse {title}"
        } else {
            "Expand {title}"
        },
        &[("title", Value::Text(title.to_owned()))],
    ))
}

fn timing(agent: &RuntimeSubagent) -> AgentTiming {
    AgentTiming {
        status: agent.status.clone(),
        started_at: agent.started_at.clone(),
        completed_at: agent.completed_at.clone(),
    }
}

fn elapsed(timing: AgentTiming, environment: t3_client::types::EnvironmentId) -> impl IntoElement {
    crate::screens::thread::subagents::subagent_elapsed(timing, environment, false)
}

fn phase_status(phase: &WorkflowPhase<'_>) -> &'static str {
    if phase.state == WorkflowPhaseState::Running {
        "running"
    } else if phase
        .members
        .iter()
        .any(|member| member.status == Status::Failed)
    {
        "failed"
    } else if phase
        .members
        .iter()
        .any(|member| matches!(member.status, Status::Cancelled | Status::Interrupted))
    {
        "stopped"
    } else if phase.state == WorkflowPhaseState::Done {
        "done"
    } else {
        "not started"
    }
}

fn phase_timing(phase: &WorkflowPhase<'_>) -> AgentTiming {
    let running = phase.state == WorkflowPhaseState::Running;
    let completed_at = (!running)
        .then(|| {
            phase
                .members
                .iter()
                .filter_map(|member| member.completed_at.as_ref())
                .max_by(|a, b| a.0.cmp(&b.0))
                .cloned()
        })
        .flatten();
    let started_at = (running || completed_at.is_some())
        .then(|| {
            phase
                .members
                .iter()
                .filter_map(|member| member.started_at.as_ref())
                .min_by(|a, b| a.0.cmp(&b.0))
                .cloned()
        })
        .flatten();
    AgentTiming {
        status: if running {
            Status::Running
        } else {
            Status::Completed
        },
        started_at,
        completed_at,
    }
}

#[derive(Clone, PartialEq)]
struct PhaseRow {
    index: u64,
    title: String,
    running: bool,
    status: &'static str,
    settled: usize,
    timing: AgentTiming,
    members: Vec<RuntimeSubagent>,
}

fn phase_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    controls: RowControls,
    workflow: Memo<Option<NodeId>>,
    environment: t3_client::types::EnvironmentId,
    phase: ReadSignal<PhaseRow>,
    projected: Memo<Option<Rc<OrchestrationV2Subagent>>>,
) -> impl IntoElement {
    let index = phase.with_untracked(|phase| phase.index);
    let phase_key = move || workflow.get().map(|id| (id, index));
    let open = move || {
        let key = phase_key();
        key.is_some_and(|key| {
            controls.phase_open.with(|rows| {
                rows.get(&key)
                    .copied()
                    .unwrap_or_else(|| phase.with(|phase| phase.running))
            })
        })
    };
    let clock_environment = environment.clone();
    let clock = computed(move || phase.with(|phase| phase.timing.clone()));
    let header = view()
        .role(AccessibilityRole::Button)
        .label(move || phase.with(|phase| SharedString::from(tr(
            if open() { "Collapse {title} phase, {status}" } else { "Expand {title} phase, {status}" },
            &[("title", Value::Text(phase.title.clone())), ("status", Value::Text(t(phase.status)))],
        ))))
        .accessibility_state(move || nsh_core::AccessibilityState { expanded: Some(open()), ..Default::default() })
        .app_class(tw("flex w-full items-center gap-2 rounded-md px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(icon_with_class(Icon::ChevronDown, "size-4"))
        .child(text(move || SharedString::from(phase.with(|phase| phase.title.clone())))
            .app_class(tw("min-w-0 flex-1 truncate text-xs")))
        .child(when(move || phase.with(|phase| phase.status == "failed"), || {
            text(t("Failed")).app_class(tw("text-xs text-destructive"))
        }))
        .child(text(move || phase.with(|phase| {
            let count = phase.members.len() as u32;
            tr(
                if count == 1 { "{settled}/{count} agent" } else { "{settled}/{count} agents" },
                &[("settled", Value::from(phase.settled as u32)), ("count", Value::from(count))],
            )
        })).app_class(tw("text-xs text-muted-foreground")))
        .child(dynamic(move || elapsed(clock.get(), clock_environment.clone())))
        .on_press(move || {
            let next = !open();
            if let Some(key) = phase_key() {
                controls.phase_open.update(|rows| { rows.insert(key, next); });
            }
        });
    view().child(header).child(when(open, move || {
        let environment = environment.clone();
        view().app_class(tw("flex flex-col")).child(each(
            move || phase.with(|phase| phase.members.clone()),
            |member: &RuntimeSubagent| member.id.clone(),
            move |member, _| member_row(c, actions, environment.clone(), member, projected),
        ))
    }))
}

fn member_row<P: Platform + Clone + 'static>(
    c: Stored<ClientRuntime<P>>,
    actions: Actions,
    environment: t3_client::types::EnvironmentId,
    member: ReadSignal<RuntimeSubagent>,
    projected: Memo<Option<Rc<OrchestrationV2Subagent>>>,
) -> AnyElement {
    let clock_environment = environment.clone();
    let target = computed(move || {
        member.with(|member| {
            member.child_thread_id.as_ref().map(|id| ThreadKey {
                environment: environment.clone(),
                thread: ThreadId(id.clone()),
            })
        })
    });
    let title = computed(move || member.with(|member| member.title.clone()));
    let status = computed(move || {
        member.with(|member| t3_client::thread_views::relationships::item_status(&member.status))
    });
    let driver = computed(move || {
        projected.with(|projected| projected.as_ref().map(|agent| agent.driver.0.clone()))
    });
    let clock = computed(move || member.with(timing));
    let trigger = view()
        .role(AccessibilityRole::Button)
        .label(move || tr("Open {title} chat", &[("title", Value::Text(title.get()))]))
        .accessibility_description(move || SharedString::from(status.get()))
        .disabled(move || target.with(Option::is_none))
        .app_class(tw("flex w-full items-center gap-2 rounded-md px-2 py-1 hover:bg-accent focus-visible:ring-2"))
        .child(view().accessible(false).app_class(tw("relative size-4 shrink-0"))
            .child(dynamic(move || driver.get().map_or_else(
                || icon_with_class(Icon::Bot, "size-4").into_element(),
                |driver| crate::ui::icon::provider_icon(&driver, &driver, "size-4").into_element(),
            )))
            .child(dynamic(move || relationship_status_dot(status.get()).test_id("workflow-member-status-dot"))))
        .child(text(move || SharedString::from(title.get())).app_class(tw("min-w-0 flex-1 truncate text-sm")))
        .child(dynamic(move || elapsed(clock.get(), clock_environment.clone())))
        .on_press(move || {
            if actions.current(&c.get())
                && let (Some(nav), Some(target)) = (actions.nav, target.get_untracked())
            {
                nav.open(Route::Thread(target));
            }
        });
    let parent = actions.origin.with(|origin| origin.key.clone());
    thread_details_hover_card(trigger, Placement::Left, move || {
        relationship_subagent_card(parent.clone(), move || {
            Some((title.get(), member.get(), projected.get()?))
        })
    })
    .into_element()
}

#[cfg(test)]
mod lookup_tests {
    use super::*;

    #[test]
    fn relationship_elapsed_uses_the_typescript_compact_labels() {
        use serde_json::{Value, json};
        let prefix = "apps/web/src/components/chat/AgentElapsed.tsx";
        let oracle = format!(
            r#"
            import {{ readFileSync }} from 'node:fs';
            import {{ stripTypeScriptTypes }} from 'node:module';
            const content = readFileSync('{prefix}', 'utf8');
            const helpers = content.slice(content.indexOf('function formatCompactElapsedSeconds'), content.indexOf('export function AgentElapsed'));
            const run = new Function('seconds', stripTypeScriptTypes(helpers) +
                'return seconds.map(formatCompactElapsedSeconds);');
            console.log(JSON.stringify(run(JSON.parse(process.argv[1]))));
        "#
        );
        let seconds = [
            -1, 0, 59, 60, 3599, 3600, 3899, 4200, 11000, 35999, 36000, 87500,
        ];
        let output = std::process::Command::new("node")
            .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
            .args([
                "--disable-warning=ExperimentalWarning",
                "--input-type=module",
                "-e",
                &oracle,
                &json!(seconds).to_string(),
            ])
            .output()
            .expect("run elapsed oracle");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected: Value = serde_json::from_slice(&output.stdout).expect("elapsed labels");
        let actual = seconds.map(|seconds| {
            crate::screens::thread::subagents::format_compact_elapsed_seconds(seconds)
        });
        assert_eq!(json!(actual), expected);
    }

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
            agent: None,
            stop: None,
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

    #[test]
    fn phase_status_and_elapsed_endpoints_match_typescript() {
        use serde_json::{Value, json};
        use t3_client::thread_views::threads::subagent_runtime::projected_subagents_to_runtime;
        use t3_contracts::{orchestration_v2::OrchestrationV2Subagent, wire::WireDateTime};
        let sample = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/samples/OrchestrationV2Subagent.jsonl"
        ));
        let template: OrchestrationV2Subagent =
            serde_json::from_str(sample.lines().next().expect("agent sample")).expect("agent");
        let time = |seconds| WireDateTime(format!("2026-01-01T00:00:{seconds:02}Z"));
        let active = [
            (Status::Running, Some(time(10)), None),
            (Status::Waiting, Some(time(1)), None),
        ];
        let settled = [
            (Status::Interrupted, Some(time(4)), Some(time(15))),
            (Status::Failed, Some(time(7)), Some(time(20))),
        ];
        let mut inputs = Vec::new();
        let mut actual = Vec::new();
        for (state, wire_state, entries) in [
            (WorkflowPhaseState::Pending, "pending", [].as_slice()),
            (WorkflowPhaseState::Running, "running", active.as_slice()),
            (WorkflowPhaseState::Done, "done", settled.as_slice()),
            (WorkflowPhaseState::Done, "done", &settled[..1]),
        ] {
            let entries: Vec<_> = entries
                .iter()
                .map(|(status, started_at, completed_at)| {
                    let mut agent = template.clone();
                    agent.workflow = None;
                    agent.status = status.clone();
                    agent.started_at = started_at.clone();
                    agent.completed_at = completed_at.clone();
                    agent
                })
                .collect();
            let agents = projected_subagents_to_runtime(&entries, |ms| {
                WireDateTime(t3_client::time::iso_from_epoch_ms(ms))
            });
            let phase = WorkflowPhase {
                index: 0,
                title: "Phase".into(),
                state,
                settled_count: 0,
                members: agents.iter().collect(),
            };
            inputs.push(json!({ "state": wire_state, "members": agents.iter().map(|member| json!({
            "status": member.status, "startedAt": member.started_at, "completedAt": member.completed_at,
        })).collect::<Vec<_>>() }));
            let elapsed = phase_timing(&phase);
            actual.push(json!([phase_status(&phase), {
            "status":elapsed.status,"startedAt":elapsed.started_at,"completedAt":elapsed.completed_at,
        }]));
        }
        let oracle = r#"
        import { readFileSync } from 'node:fs';
        import { stripTypeScriptTypes } from 'node:module';
        const content = readFileSync('apps/web/src/components/chat/ThreadLineageWorkflowRow.tsx', 'utf8');
        const helpers = content.slice(content.indexOf('function phaseElapsed'), content.indexOf('function WorkflowMemberRow'));
        const run = new Function('phases', stripTypeScriptTypes(helpers) +
            'return phases.map(phase => [phaseStatusLabel(phase), phaseElapsed(phase)]);');
        console.log(JSON.stringify(run(JSON.parse(process.argv[1]))));
    "#;
        let output = std::process::Command::new("node")
            .current_dir(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
            .args([
                "--disable-warning=ExperimentalWarning",
                "--input-type=module",
                "-e",
                oracle,
                &json!(inputs).to_string(),
            ])
            .output()
            .expect("run workflow oracle");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let expected: Value = serde_json::from_slice(&output.stdout).expect("phase oracle result");
        assert_eq!(json!(actual), expected);
    }
}
