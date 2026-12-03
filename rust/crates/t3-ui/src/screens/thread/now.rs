use std::{rc::Rc, time::Duration};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    thread_views::{
        thread_ops::{
            ThreadOperations,
            now::{CurrentThread, GoalCommand, ThreadNowBinding},
        },
        threads::{
            execution::{
                BACKGROUND_WORK_STOP_RETRY_AFTER_MS, BackgroundWorkStopRequest,
                RunStopPresentation, StopState, is_background_work_stop_pending,
            },
            execution_presentation::{
                BackgroundTaskDetails, BackgroundWorkPresentation, background_task_details,
                present_pending_background_work, present_provider_goal,
            },
            pending_work::task_id,
            shell::{ThreadShellView, child_thread_inputs_title},
        },
    },
    types::{SyncStatus, ThreadKey},
    view_logic::{
        chat_view::derive_thread_pending_background_tasks, session::timestamps::format_duration,
    },
    work_log::command_display_text,
};
use t3_contracts::{
    orchestration_v2::{ForceStopThreadResultOutcome, OrchestrationV2ProviderGoal},
    orchestration_v2_id_table::IdOrIndex,
};

use crate::{
    i18n::{Text, Value, tr},
    runtime::{
        Shared, rt,
        tasks::{TaskOwner, watch},
    },
    screens::composer::banners::{NoticeContent, NoticeTextStyle, notice_text},
    state::nav::{Navigator, Route},
    theme::{palette, tw},
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{dialog, dialog_header, dialog_panel, dialog_popup, dialog_title},
        icon::{Icon, icon},
        toast::{self, ToastOptions},
    },
};

pub(super) fn action(
    label: impl Into<Text>,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(label.into().resolve().to_string()),
        ButtonVariant::Link,
        ButtonSize::Xs,
        disabled,
        on_press,
    )
    .into_element()
}

pub(super) fn failure(title: &'static str, error: &ClientError) {
    if matches!(error, ClientError::Cancelled) || toast::report_interrupted_write(error) {
        return;
    }
    toast::toast_manager().add(toast::stacked_thread_toast(ToastOptions {
        variant: toast::Variant::Error,
        title: title.into(),
        description: Some(Text::content(error.to_string())),
        ..Default::default()
    }));
}

pub(super) fn selected(key: &ThreadKey) -> CurrentThread {
    let key = key.clone();
    let nav = use_context::<Navigator>();
    let embedded = nav.and_then(|nav| {
        let parent = nav.top().thread()?.clone();
        if parent == key || parent.environment != key.environment {
            return None;
        }
        let host = use_context::<crate::screens::panel::PanelHost>()?;
        Some((host.panel(parent.clone()), parent))
    });
    Rc::new(move || {
        let current = nav
            .and_then(|nav| nav.stack.try_get())
            .and_then(|stack| stack.last()?.thread().cloned());
        let side_chat_selected = embedded.as_ref().is_some_and(|(panel, parent)| {
            current.as_ref() == Some(parent) && panel.try_get().as_ref()
                .and_then(t3_client::view_logic::shell::panels::Panel::active)
                .is_some_and(|surface| matches!(&surface.content,
                    crate::screens::panel::SurfaceContent::SideChat { thread_id } if thread_id == &key.thread
                ))
        });
        (nav.is_none() || current.as_ref() == Some(&key) || side_chat_selected).then(|| key.clone())
    })
}

pub(super) fn live_binding<P: Platform + Clone + 'static>(
    service: ThreadOperations<P>,
    key: ThreadKey,
) -> Memo<Option<ThreadNowBinding>> {
    let state = rt().store.shell_state(key.environment.clone(), |state| {
        state.map(|s| (s.session, s.status))
    });
    computed(move || {
        state.get();
        service.bind_now(&key)
    })
}

impl<P: Platform + Clone + 'static> Now<P> {
    fn open(&self, target: ThreadKey, side_chat: bool) {
        if let Err(error) = self
            .binding
            .as_ref()
            .ok_or(ClientError::SessionChanged)
            .and_then(|binding| self.service.check_now(binding, (self.current)().as_ref()))
        {
            toast::report_session_refusal(&error);
            return;
        }
        if side_chat
            && target.environment == self.key.environment
            && let Some(host) = self.panel
        {
            use crate::screens::panel::{Action, Surface, SurfaceContent};
            host.apply(
                &self.key,
                Action::OpenSurface(Surface {
                    id: format!("side-chat:{}", target.thread.0),
                    content: SurfaceContent::SideChat {
                        thread_id: target.thread,
                    },
                }),
            );
        } else if let Some(nav) = self.nav {
            nav.open(Route::Thread(target));
        }
    }

    fn run(
        &self,
        operation: impl FnOnce(
            ThreadOperations<P>,
            ThreadNowBinding,
            CurrentThread,
        ) -> LocalBoxFuture<'static, ()>,
    ) {
        let Some(binding) = self.binding.clone() else {
            failure("Thread action failed", &ClientError::SessionChanged);
            return;
        };
        self.tasks.spawn(operation(
            self.service.clone(),
            binding,
            self.current.clone(),
        ));
    }
}

#[derive(Clone)]
struct Now<P: Platform + Clone + 'static> {
    key: ThreadKey,
    service: ThreadOperations<P>,
    binding: Option<ThreadNowBinding>,
    current: CurrentThread,
    nav: Option<Navigator>,
    panel: Option<crate::screens::panel::PanelHost>,
    tasks: TaskOwner,
}

pub(super) fn thread_now_with_client<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    key: ThreadKey,
) -> AnyElement {
    let runtime = rt();
    let service = client.thread_actions();
    let binding = live_binding(service.clone(), key.clone());
    let now = Now {
        binding: None,
        current: selected(&key),
        nav: use_context::<Navigator>(),
        panel: use_context(),
        tasks: TaskOwner::here(),
        service,
        key: key.clone(),
    };
    let projection = runtime.store.thread_state(key.clone(), |state| {
        state.and_then(|state| state.projection.clone()).map(Shared)
    });
    let shell = {
        let id = key.thread.clone();
        runtime
            .store
            .shell_state(key.environment.clone(), move |state| {
                state
                    .and_then(|state| t3_client::state::selectors::thread_shell(state, &id))
                    .cloned()
            })
    };
    let sync = runtime.store.thread_state(key.clone(), |state| {
        let state = state?;
        match state.status {
            SyncStatus::Empty | SyncStatus::Cached | SyncStatus::Synchronizing => {
                Some(if state.projection.is_some() {
                    "Syncing messages..."
                } else {
                    "Loading messages..."
                })
            }
            SyncStatus::Deleted | SyncStatus::Live => None,
        }
    });
    let shell_present = computed(move || shell.with(Option::is_some));
    let delayed_sync = signal(None);
    effect(move || {
        let phase = sync.get().filter(|_| shell_present.get());
        delayed_sync.set(None);
        if phase.is_some() {
            set_timeout(Duration::from_millis(400), move || delayed_sync.set(phase));
        }
    });
    let mut all_changes = client.store().subscribe();
    let clock = signal(client.usage_clock_ms());
    set_interval(Duration::from_secs(1), move || {
        clock.set(client.usage_clock_ms())
    });
    let stop_busy = signal(false);
    let goal_busy = signal(false);
    let background_stop = signal(None::<Rc<BackgroundWorkStopRequest>>);
    let details_open = signal(false);
    let details_binding = signal(None::<ThreadNowBinding>);
    let tasks = computed(move || {
        projection.with(|projection| {
            derive_thread_pending_background_tasks(projection.as_deref(), |at| {
                t3_client::time::epoch_ms(&at.0).unwrap_or_default()
            })
            .unwrap_or_default()
        })
    });
    let details = {
        let thread = key.thread.clone();
        computed(move || {
            let p = projection.get()?;
            let tasks = tasks.get();
            let work = present_pending_background_work(&tasks, command_display_text)?;
            Some(
                work.items
                    .iter()
                    .filter_map(|item| {
                        let task = tasks.iter().find(|task| task_id(task) == item.task_id)?;
                        Some(background_task_details(
                            task,
                            &p.turn_items,
                            &thread,
                            item.kind,
                        ))
                    })
                    .collect::<Vec<_>>(),
            )
        })
    };
    effect(move || {
        if details.with(Option::is_none) && details_open.get_untracked() {
            details_open.set(false);
        }
    });
    let details_dialog = background_details(&now, details, details_open, details_binding);
    let children = {
        let service = now.service.clone();
        let key = key.clone();
        let read = move || {
            let shells = service.shell_views();
            shells
                .child_inputs(&key)
                .into_iter()
                .cloned()
                .map(Shared)
                .collect::<Vec<_>>()
        };
        let children = signal(read());
        watch(async move {
            while all_changes.next().await.is_some() {
                children.set(read());
            }
        });
        children
    };
    view()
        .child(dynamic(move || {
            let now = Now {
                binding: binding.get(),
                ..now.clone()
            };
            let shell = shell.get();
            let projection = projection.get();
            let p = projection.as_deref();
            let tasks = tasks.get();
            let stop = p
                .and_then(t3_client::thread_views::threads::execution::present_run_stop)
                .filter(|stop| !stop.background || !tasks.is_empty());
            let parent_waiting = shell
                .as_ref()
                .is_some_and(|s| s.pending_runtime_request.is_some())
                || p.is_some_and(|p| {
                    p.runtime_requests.iter().any(|r| {
                        r.status == t3_contracts::orchestration_v2::RuntimeRequestStatus::Pending
                    })
                });
            let binding_available = now.binding.is_some();
            let operate = binding_available && now.service.can_operate(&now.key);
            let (attention, work) = match stop.as_ref().map(|stop| stop.state) {
                Some(StopState::Unresponsive) => (
                    stop.as_ref()
                        .map(|stop| stop_item(&now, stop, stop_busy, clock)),
                    true,
                ),
                _ if parent_waiting => (None, stop.is_none()),
                _ => (
                    child_item(&now, children.get(), binding_available),
                    stop.is_none(),
                ),
            };
            let work = if work {
                present_pending_background_work(&tasks, command_display_text).map(|presentation| {
                    let live = p.is_some_and(|p| {
                        p.runs.iter().any(|r| {
                            t3_client::thread_views::threads::execution::interruptible_status(
                                &r.status,
                            )
                        })
                    });
                    let open_details = {
                        let binding = now.binding.clone();
                        move || {
                            details_binding.set(binding.clone());
                            details_open.set(true);
                        }
                    };
                    background_item(
                        &now,
                        presentation,
                        details.get().unwrap_or_default(),
                        !operate || live,
                        background_stop,
                        clock,
                        open_details,
                    )
                })
            } else {
                stop.as_ref()
                    .map(|stop| stop_item(&now, stop, stop_busy, clock))
            };
            let working = p.is_some_and(|p| {
                p.runs.iter().any(|r| {
                    t3_client::thread_views::threads::execution::activity_status(&r.status)
                })
            });
            let goal = shell
                .as_ref()
                .and_then(|s| s.goal.as_ref()?.as_ref())
                .map(|goal| goal_item(&now, goal, working, operate, goal_busy));
            view()
                .child(attention)
                .child(work)
                .child(
                    delayed_sync
                        .get()
                        .filter(|_| binding_available)
                        .map(|phase| line(Icon::RefreshCw, phase.into(), None, vec![])),
                )
                .child(goal)
        }))
        .child(details_dialog)
        .into_element()
}

fn line(
    glyph: Icon,
    title: Text,
    description: Option<NoticeContent>,
    actions: Vec<AnyElement>,
) -> AnyElement {
    let label = Text::content(tr(
        "Show details: {title}",
        &[("title", Value::from(title.resolve().to_string()))],
    ));
    let notice = match description {
        None => NoticeContent::from(title.clone()),
        Some(description) => {
            let full = Text::content(format!(
                "{} {}",
                title.resolve(),
                description.text.resolve()
            ));
            NoticeContent {
                text: full,
                rich: description.rich.map(|rich| {
                    Rc::new(move || {
                        let title = title.clone();
                        view()
                            .flex_row()
                            .gap(px(6.))
                            .child(text(move || title.resolve()))
                            .child(rich())
                            .into_element()
                    }) as Rc<dyn Fn() -> AnyElement>
                }),
            }
        }
    };
    view()
        .app_class(tw(
            "w-full min-w-0 flex items-center gap-1.5 px-1 pb-2 text-xs text-muted-foreground",
        ))
        .child(icon(glyph, 14., || palette().muted_foreground))
        .child(notice_text(
            notice,
            NoticeTextStyle::Title,
            signal(0.),
            label,
        ))
        .child(
            view()
                .app_class(tw("flex flex-row items-center"))
                .gap(px(10.))
                .children(actions),
        )
        .into_element()
}

fn elapsed(clock: Signal<u64>, start: i64) -> AnyElement {
    text(move || format_duration(((clock.get() as i64 - start).max(1000)) as f64))
        .app_class(tw("tabular-nums"))
        .into_element()
}

fn child_item<P: Platform + Clone + 'static>(
    now: &Now<P>,
    children: Vec<Shared<ThreadShellView>>,
    enabled: bool,
) -> Option<AnyElement> {
    let first = children.first()?.0.clone();
    let rows = children.iter().map(|child| &child.0).collect::<Vec<_>>();
    let title = child_thread_inputs_title(&rows);
    let approval = first.has_pending_approvals();
    let target = first.key.clone();
    let side_chat = first.source.lineage.side_chat == Some(Some(true));
    let open = now.clone();
    let names = children
        .iter()
        .map(|child| child.source.title.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let related = now.clone();
    let description = NoticeContent {
        text: Text::content(names),
        rich: Some(Rc::new(move || {
            view()
                .flex_row()
                .gap(px(2.))
                .children(
                    children
                        .iter()
                        .enumerate()
                        .map(|(index, child)| {
                            let related = related.clone();
                            let key = child.key.clone();
                            let side_chat = child.source.lineage.side_chat == Some(Some(true));
                            view()
                                .flex_row()
                                .child(action(
                                    Text::content(child.source.title.clone()),
                                    move || !enabled,
                                    move || related.open(key.clone(), side_chat),
                                ))
                                .child(
                                    (index + 1 < children.len())
                                        .then(|| text(Text::content(",").resolve())),
                                )
                        })
                        .collect::<Vec<_>>(),
                )
                .into_element()
        })),
    };
    Some(line(
        if approval {
            Icon::ShieldQuestionMark
        } else {
            Icon::MessageCircle
        },
        Text::content(title),
        Some(description),
        vec![action(
            if approval {
                "Open approval"
            } else {
                "Open question"
            },
            move || !enabled,
            move || open.open(target.clone(), side_chat),
        )],
    ))
}

fn goal_item<P: Platform + Clone + 'static>(
    now: &Now<P>,
    goal: &OrchestrationV2ProviderGoal,
    working: bool,
    operate: bool,
    busy: Signal<bool>,
) -> AnyElement {
    let goal = present_provider_goal(goal, working, |ms| format_duration(ms as f64));
    let title = Text::from(goal.title);
    let title = goal.usage.map_or(title.clone(), |usage| {
        Text::content(format!("{} · {usage}", title.resolve()))
    });
    let command = |label, command| {
        let now = now.clone();
        action(
            label,
            move || !operate || busy.get(),
            move || {
                let key = now.key.clone();
                now.run(move |service, binding, current| {
                    busy.set(true);
                    async move {
                        let result = service.goal_now(&binding, &current, command).await;
                        let _ = busy.try_set(false);
                        if let Err(error) = result
                            && !toast::report_interrupted_write(&error)
                        {
                            service.set_local_thread_error(key, error.to_string());
                        }
                    }
                    .boxed_local()
                })
            },
        )
    };
    let mut actions = Vec::new();
    if goal.can_resume && !working {
        actions.push(command("Resume", GoalCommand::Resume));
        actions.push(text(Text::content("·").resolve()).into_element());
    }
    actions.push(command("Clear", GoalCommand::Clear));
    line(
        Icon::Target,
        title,
        Some(Text::content(goal.objective).into()),
        actions,
    )
}

fn stop_item<P: Platform + Clone + 'static>(
    now: &Now<P>,
    stop: &RunStopPresentation,
    busy: Signal<bool>,
    clock: Signal<u64>,
) -> AnyElement {
    let unresponsive = stop.state == StopState::Unresponsive;
    let mut actions = Vec::new();
    if let Some(start) = t3_client::time::epoch_ms(&stop.requested_at.0) {
        actions.push(elapsed(clock, start));
    }
    if unresponsive
        && now.binding.is_some()
        && now.service.can_force_stop_now(&now.key)
        && let IdOrIndex::Id(run) = &stop.run_id
    {
        let now = now.clone();
        let run = run.clone();
        actions.push(action(if busy.get() { "Force stopping..." } else { "Force stop" }, move || busy.get(), move || {
            let run = run.clone();
            now.run(move |service, binding, current| {
                busy.set(true);
                async move {
                    let result = service.force_stop_now(&binding, &current, run).await;
                    let _ = busy.try_set(false);
                    match result {
                        Err(error) => failure("Could not force stop the agent", &error),
                        Ok(result) => match result.outcome {
                            ForceStopThreadResultOutcome::Releasing => {
                                toast::toast_manager().add(ToastOptions { variant: toast::Variant::Info, title: "Turn stopped; the agent is still shutting down".into(), ..Default::default() });
                            }
                            ForceStopThreadResultOutcome::Shared => {
                                let others = result.shared_with_thread_ids.len();
                                let description = match others {
                                    0 => tr("It is shared with other working threads. Stop those to free it.", &[]),
                                    1 => tr("It is shared with 1 working thread. Stop those to free it.", &[]),
                                    count => tr("It is shared with {count} working threads. Stop those to free it.", &[("count", Value::from(count.to_string()))]),
                                };
                                toast::toast_manager().add(ToastOptions { variant: toast::Variant::Info, title: "Turn stopped; the agent process kept running".into(), description: Some(Text::content(description)), ..Default::default() });
                            }
                            ForceStopThreadResultOutcome::Killed | ForceStopThreadResultOutcome::Released => {}
                        },
                    }
                }.boxed_local()
            });
        }));
    }
    line(
        if unresponsive {
            Icon::TriangleAlert
        } else {
            Icon::CircleStop
        },
        if unresponsive {
            "Agent not responding to Stop".into()
        } else {
            "Stopping".into()
        },
        unresponsive.then(|| {
            Text::from("It may be short on memory. Force stop kills its processes.").into()
        }),
        actions,
    )
}

fn background_item<P: Platform + Clone + 'static>(
    now: &Now<P>,
    work: BackgroundWorkPresentation,
    rows: Vec<BackgroundTaskDetails>,
    disabled: bool,
    request: Signal<Option<Rc<BackgroundWorkStopRequest>>>,
    clock: Signal<u64>,
    open_details: impl Fn() + 'static,
) -> AnyElement {
    let ids = work
        .items
        .iter()
        .map(|item| item.task_id.clone())
        .collect::<Vec<_>>();
    let pending = {
        let key = now.key.clone();
        let ids = ids.clone();
        move || {
            let request = request.get();
            is_background_work_stop_pending(
                request.as_deref(),
                &key,
                &ids.iter().map(String::as_str).collect::<Vec<_>>(),
                request
                    .as_ref()
                    .and_then(|stop| stop.retry_at)
                    .is_some_and(|at| clock.get() >= at),
            )
        }
    };
    let single = (rows.len() == 1).then(|| &rows[0]);
    let description = if let Some(row) = single {
        row.activity.clone()
    } else if let Some((index, row)) = rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.activity.is_some())
        .max_by_key(|(index, row)| (row.updated_ms, std::cmp::Reverse(*index)))
    {
        row.activity
            .as_ref()
            .map(|activity| format!("{}: {activity}", work.items[index].label))
    } else {
        Some(
            work.items
                .iter()
                .map(|item| item.label.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        )
    };
    let mut actions = Vec::new();
    if let Some(start) = single.and_then(|row| row.started_ms) {
        actions.push(elapsed(clock, start));
    }
    let child = single.and_then(|row| row.child.clone());
    actions.push(action("Details", || false, open_details));
    if let Some(child) = child {
        let now = now.clone();
        actions.push(action(
            "Open",
            || false,
            move || {
                now.open(
                    ThreadKey {
                        environment: now.key.environment.clone(),
                        thread: child.clone(),
                    },
                    false,
                )
            },
        ));
    }
    let controller = now.clone();
    actions.push(
        dynamic(move || {
            let stopping = pending();
            let ids = ids.clone();
            let controller = controller.clone();
            action(
                if stopping { "Stopping..." } else { "Stop" },
                move || disabled || stopping,
                move || {
                    let stop = Rc::new(BackgroundWorkStopRequest {
                        thread: controller.key.clone(),
                        task_ids: ids.clone(),
                        retry_at: None,
                    });
                    controller.run(move |service, binding, current| {
                        request.set(Some(stop.clone()));
                        async move {
                            let result = service.stop_background_now(&binding, &current).await;
                            let next = result.is_ok().then(|| {
                                Rc::new(BackgroundWorkStopRequest {
                                    retry_at: Some(
                                        clock.get_untracked() + BACKGROUND_WORK_STOP_RETRY_AFTER_MS,
                                    ),
                                    ..(*stop).clone()
                                })
                            });
                            let _ = request.try_set(next);
                            if let Err(error) = result
                                && !matches!(error, ClientError::Cancelled)
                                && !toast::report_interrupted_write(&error)
                            {
                                service
                                    .set_local_thread_error(stop.thread.clone(), error.to_string());
                            }
                        }
                        .boxed_local()
                    });
                },
            )
        })
        .into_element(),
    );
    line(
        if work.items.iter().all(|item| item.kind != "subagent") {
            Icon::Terminal
        } else {
            Icon::CircleDashed
        },
        Text::content(work.title),
        description.map(|text| Text::content(text).into()),
        actions,
    )
}

fn background_details<P: Platform + Clone + 'static>(
    now: &Now<P>,
    rows: Memo<Option<Vec<BackgroundTaskDetails>>>,
    shown: Signal<bool>,
    binding: Signal<Option<ThreadNowBinding>>,
) -> AnyElement {
    let env = now.key.environment.clone();
    let open = now.clone();
    dialog(shown, move |state| {
        dialog_popup(state, Default::default(), move || {
            let open = open.clone();
            let env = env.clone();
            let runtime = rt();
            view()
                .child(dialog_header(
                    state,
                    dialog_title(state, || "Background work".into()),
                ))
                .child(dialog_panel(
                    state,
                    dynamic(move || {
                        let open = Now {
                            binding: binding.get(),
                            ..open.clone()
                        };
                        view().flex_col().gap(px(18.)).children(
                            rows.get()
                                .unwrap_or_default()
                                .into_iter()
                                .map(|row| {
                                    let open = open.clone();
                                    let environment = env.clone();
                                    let output = row.output.as_ref().and_then(|(thread, item)| {
                                        let key = ThreadKey {
                                            environment: environment.clone(),
                                            thread: thread.clone(),
                                        };
                                        runtime
                                            .backend()
                                            .command_output_streaming(&environment)
                                            .then(|| runtime.backend().command_output(&key, item))
                                            .flatten()
                                    });
                                    view()
                                        .flex_col()
                                        .gap(px(8.))
                                        .child(
                                            view()
                                                .app_class(tw("flex flex-row justify-between"))
                                                .child(text(row.title))
                                                .child(text(
                                                    Text::from(if row.waiting {
                                                        "Waiting"
                                                    } else {
                                                        "Running"
                                                    })
                                                    .resolve(),
                                                )),
                                        )
                                        .child(row.command.map(|command| {
                                            text(command).app_class(tw(
                                                "border rounded-md p-3 font-mono text-xs",
                                            ))
                                        }))
                                        .child(
                                            output.map(
                                                super::rows::command_output::command_output_panel,
                                            ),
                                        )
                                        .child(row.child.map(|thread| {
                                            action(
                                                "Open thread",
                                                || false,
                                                move || {
                                                    shown.set(false);
                                                    open.open(
                                                        ThreadKey {
                                                            environment: environment.clone(),
                                                            thread: thread.clone(),
                                                        },
                                                        false,
                                                    );
                                                },
                                            )
                                        }))
                                })
                                .collect::<Vec<_>>(),
                        )
                    }),
                ))
        })
    })
    .into_element()
}
