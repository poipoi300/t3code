//! UsagePage.tsx and its route modal.
mod controls;
mod overview;
mod preferences;
mod prices;
mod window;
use crate::{
    i18n::{Value, t, tr},
    keys::bindings::{Keybindings, Scope},
    runtime::{
        rt,
        tasks::{TaskOwner, watch},
    },
    screens::{
        composer::banners::{
            PendingResetCredit, reset_credit_confirm_dialog, reset_credit_outcome_text,
        },
        settings::shell::region,
    },
    state::{
        layout::layout_class,
        nav::{Navigator, Route, navigator},
        url::UrlState,
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
        scroll_area::scroll_area,
    },
};
use futures::StreamExt;
use nsh_core::prelude::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use t3_client::{
    composition::{
        ClientRuntime,
        usage::{ResetCreditTarget, UsageTarget},
    },
    platform::Platform,
    services::usage::{
        limits::{Limits, ResetCreditChoice, WindowKey, limits},
        overview::{PROVIDERS, Report, merge},
    },
    types::{EnvironmentId, Generation, QueryState},
};
use t3_contracts::{
    server::ServerConfig,
    usage::{UsageSummary, UsageSummaryInput},
};
type Reports = BTreeMap<EnvironmentId, QueryState<Rc<UsageSummary>>>;
/// Config snapshots can change for unrelated settings while a report is in flight.
#[derive(Clone)]
struct ReadTarget {
    id: EnvironmentId,
    generation: Generation,
    config: Option<Rc<ServerConfig>>,
}
impl PartialEq for ReadTarget {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.generation == other.generation
            && match (&self.config, &other.config) {
                (Some(a), Some(b)) => {
                    a.settings.usage_model_filter == b.settings.usage_model_filter
                        && a.settings.usage_price_overrides == b.settings.usage_price_overrides
                        && a.settings.usage_model_aliases == b.settings.usage_model_aliases
                }
                (None, None) => true,
                _ => false,
            }
    }
}

struct ReportTask {
    target: ReadTarget,
    window: UsageSummaryInput,
    task: Spawned<()>,
}

#[derive(Clone, Copy)]
struct Page {
    metric: Signal<&'static str>,
    days: Signal<u32>,
    selected: Signal<Option<BTreeSet<String>>>,
    hidden: Signal<BTreeSet<String>>,
    model: Signal<Option<(&'static str, String)>>,
    by_time: Signal<bool>,
    refresh: Signal<u64>,
    price_refresh: Signal<BTreeMap<EnvironmentId, u64>>,
}
impl Page {
    fn new() -> Self {
        Self {
            metric: signal("limits"),
            days: signal(30),
            selected: signal(None),
            hidden: signal(BTreeSet::new()),
            model: signal(None),
            by_time: signal(false),
            refresh: signal(0),
            price_refresh: signal(BTreeMap::new()),
        }
    }
}
pub fn screen() -> AnyElement {
    rt().backend().client().as_ref().map_or_else(
        || {
            modal(
                text(t("Connect an environment to see limits.")).into_element(),
                || true,
            )
        },
        screen_for,
    )
}
fn close_action(nav: Navigator) -> impl Fn() + Copy {
    let urls = use_context::<UrlState>();
    move || {
        if let Some(urls) = urls {
            urls.close_modal()
        } else {
            nav.back()
        }
    }
}
fn modal(body: AnyElement, can_close: impl Fn() -> bool + Copy + 'static) -> AnyElement {
    let panel = view()
        .app_class(tw("relative flex size-full min-h-0 min-w-0 flex-col overflow-hidden bg-background text-foreground sm:max-h-[60rem] sm:max-w-[80rem] sm:rounded-2xl sm:border"))
        .child(body);
    let frame = view()
        .pointer_events(PointerEvents::BoxNone)
        .app_class(tw(
            "flex size-full items-center justify-center sm:p-6 lg:p-10",
        ))
        .child(panel);
    let nav = navigator();
    let close = close_action(nav);
    if let Some(keys) = use_context::<Keybindings>() {
        keys.register(
            Scope {
                when: Rc::new(move |event| {
                    nav.top() == Route::Usage && !event.inside_confirmation && can_close()
                }),
                context: Rc::new(move || keys.context.read().with("usagePageOpen", true)),
                ..Default::default()
            }
            .command("navigation.back", move |event| {
                event.claim();
                close();
                true
            }),
        );
    }
    let close = move || {
        if can_close() {
            close();
        }
    };
    let backdrop = view()
        .app_class(tw("absolute inset-0 bg-background/60"))
        .on_press(close);
    crate::ui::dialog::modal_layer()
        .role(AccessibilityRole::Dialog)
        .label(t("Usage"))
        .close_on_escape(true)
        .close_on_backdrop_press(true)
        .on_cancel(close)
        .app_class(tw("w-full h-full"))
        .child(backdrop)
        .child(frame)
        .into_element()
}
pub fn screen_for<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> AnyElement {
    let page = Page::new();
    preferences::bind(client, page);
    let targets = signal(client.usage_targets());
    let mut changes = client.changes();
    let runtime = client.clone();
    watch(async move {
        while changes.next().await.is_some() {
            targets.set(runtime.usage_targets());
        }
    });
    let selected = computed(move || {
        let ids = page.selected.get();
        targets.with(|all| {
            all.iter()
                .filter(|t| ids.as_ref().is_none_or(|ids| ids.contains(&t.id.0)))
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let runtime = client.clone();
    let period = computed(move || {
        let days = page.days.get();
        let _ = page.refresh.get();
        window::input(
            days,
            runtime.usage_clock_ms(),
            locale_settings().time_zone.as_str(),
        )
    });
    let reads = computed(move || {
        selected.with(|all| {
            all.iter()
                .filter(|t| t.connected && t.diagnostics)
                .map(|t| ReadTarget {
                    id: t.id.clone(),
                    generation: t.generation,
                    config: t.config.clone(),
                })
                .collect::<Vec<_>>()
        })
    });
    let reports = signal(Reports::new());
    let pending = signal(BTreeSet::<EnvironmentId>::new());
    let active_read = signal(None);
    let limits_tab = computed(move || page.metric.get() == "limits");
    let limits_now = signal(client.usage_clock_ms());
    let clock = client.clone();
    effect(move || {
        if limits_tab.get() {
            limits_now.set(clock.usage_clock_ms());
        }
    });
    let limit_refresh = controls::limits_refresh(client, selected, limits_tab, limits_now);
    let runtime = client.clone();
    let read_owner = Owner::current();
    let tasks = stored(BTreeMap::<EnvironmentId, ReportTask>::new());
    let handled = stored(0u64);
    let handled_prices = stored(BTreeMap::new());
    effect(move || {
        let use_limits = limits_tab.get();
        let reads = reads.get();
        let input = period.get();
        let refresh = page.refresh.get();
        let manual = refresh != handled.get();
        handled.replace(refresh);
        let price_refresh = page.price_refresh.get();
        let refreshed_prices = handled_prices.replace(price_refresh.clone());
        let selection = (reads.clone(), input.clone());
        let manually_refreshed = manual
            || active_read.with_untracked(|active| {
                active
                    .as_ref()
                    .is_some_and(|(previous, manual)| *manual && previous == &selection)
            });
        batch(|| {
            active_read.set((!use_limits).then_some((selection, manually_refreshed)));
            let mut previous = tasks.replace(BTreeMap::new());
            let mut next = BTreeMap::new();
            for target in reads.into_iter().filter(|_| !use_limits) {
                let id = target.id.clone();
                let refresh = manual || price_refresh.get(&id) != refreshed_prices.get(&id);
                let mut keep = false;
                if let Some(old) = previous.remove(&id) {
                    keep = old.target == target && old.window == input;
                    if keep && !refresh {
                        next.insert(id, old);
                        continue;
                    }
                    old.task.cancel();
                }
                if !keep {
                    reports.update(|reports| {
                        reports.remove(&id);
                    });
                }
                pending.update(|ids| {
                    ids.insert(id.clone());
                });
                let mut stream = runtime.usage_report(&id, input.clone(), refresh);
                let task_id = id.clone();
                let task = read_owner.run(|| {
                    watch(async move {
                        while let Some(mut state) = stream.next().await {
                            reports.update(|reports| {
                                if keep && state.value.is_none() {
                                    state.value =
                                        reports.get(&task_id).and_then(|old| old.value.clone());
                                    state.loading = state.error.is_none();
                                }
                                reports.insert(task_id.clone(), state);
                            });
                        }
                        pending.update(|ids| {
                            ids.remove(&task_id);
                        });
                    })
                });
                next.insert(
                    id,
                    ReportTask {
                        target,
                        window: input.clone(),
                        task,
                    },
                );
            }
            for (id, old) in previous {
                old.task.cancel();
                reports.update(|reports| {
                    reports.remove(&id);
                });
                pending.update(|ids| {
                    ids.remove(&id);
                });
            }
            tasks.replace(next);
        });
    });
    let prices = signal(false);
    let pending_reset = signal(None::<PendingResetCredit>);
    let pending_member = signal(None::<String>);
    let redeem_busy = signal(client.is_reset_credit_busy());
    {
        let mut reset_changes = client.reset_credit_changes();
        let runtime = client.clone();
        watch(async move {
            while reset_changes.next().await.is_some() {
                redeem_busy.set(runtime.is_reset_credit_busy());
            }
        });
    }
    let redeem_status = signal(BTreeMap::<String, (bool, String)>::new());
    let reset_tasks = TaskOwner::here();
    let nav = navigator();
    let palette = crate::screens::palette::palette_controller();
    let can_close = move || {
        !prices.get()
            && page.model.with(Option::is_none)
            && pending_reset.with(Option::is_none)
            && !palette.is_open()
    };
    preferences::shortcuts(page, move || nav.top() == Route::Usage && can_close());
    let price_model = signal(String::new());
    let on_price = move |model: String| {
        page.model.set(None);
        price_model.set(model);
        prices.set(true);
    };
    let close = close_action(navigator());
    let header = region(
        move || {
            (
                layout_class(),
                targets.with(|ts| {
                    ts.iter()
                        .map(|t| (t.id.clone(), t.label.clone()))
                        .collect::<Vec<_>>()
                }),
                page.metric.get(),
                page.days.get(),
                page.selected.get(),
                page.hidden.get(),
            )
        },
        move |(_, all, metric, days, _, _)| {
            let mut row = view()
                .app_class(tw(
                    "flex min-h-12 min-w-0 flex-row items-center gap-1 border-b px-3",
                ))
                .child(text(t("Usage")).app_class(tw("text-xs text-muted-foreground")))
                .child(controls::separator())
                .child(controls::filters(&all, page, prices))
                .child(view().flex_1());
            if metric != "limits" {
                row = row.child(controls::choice(
                    "Usage period",
                    vec![
                        ("1", t("Past 24h")),
                        ("7", t("7 days")),
                        ("30", t("30 days")),
                        ("90", t("90 days")),
                    ],
                    match days {
                        1 => "1",
                        7 => "7",
                        90 => "90",
                        _ => "30",
                    },
                    move |v| {
                        if let Ok(n) = v.parse() {
                            page.days.set(n);
                        }
                    },
                ));
            }
            row = row.child(controls::choice(
                "Usage metric",
                vec![
                    ("cost", t("Cost")),
                    ("tokens", t("Tokens")),
                    ("limits", t("Limits")),
                ],
                metric,
                move |v| {
                    page.metric.set(match v {
                        "cost" => "cost",
                        "tokens" => "tokens",
                        _ => "limits",
                    })
                },
            ));
            if metric == "limits" {
                let refresh = limit_refresh.clone();
                row = row.child(button(
                    ButtonContent::Icon {
                        icon: Icon::RefreshCw,
                        label: t("Refresh limits"),
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::IconSm,
                    move || refresh.disabled.get(),
                    move || (refresh.run)(false),
                ));
            } else {
                row = row.child(button(
                    ButtonContent::Icon {
                        icon: Icon::RefreshCw,
                        label: t("Refresh usage"),
                    },
                    ButtonVariant::Ghost,
                    ButtonSize::IconSm,
                    move || reads.with(Vec::is_empty) || !pending.with(BTreeSet::is_empty),
                    move || page.refresh.update(|n| *n += 1),
                ));
            }
            row.child(button(
                ButtonContent::Icon {
                    icon: Icon::X,
                    label: t("Close"),
                },
                ButtonVariant::Ghost,
                ButtonSize::IconSm,
                move || !can_close(),
                close,
            ))
        },
    );
    let runtime = client.clone();
    let status_targets = computed(move || {
        let selection = (reads.get(), period.get());
        let current = active_read.with(|request| {
            request
                .as_ref()
                .is_some_and(|(active, _)| active == &selection)
        });
        selected.with(|all| {
            reports.with(|reports| {
                all.iter()
                    .map(|target| {
                        let report = reports
                            .get(&target.id)
                            .filter(|_| current && target.connected && target.diagnostics);
                        ReportTarget {
                            id: target.id.clone(),
                            label: target.label.clone(),
                            connected: target.connected,
                            diagnostics: target.diagnostics,
                            value: report.and_then(|r| r.value.clone()),
                            loading: report.is_none_or(|r| r.loading),
                            failed: report.is_some_and(|r| r.error.is_some()),
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
    });
    let last_report = stored(None);
    let displayed = computed(move || {
        let current = status_targets.get();
        let window = period.get();
        let scope = (reads.get(), page.selected.get(), page.hidden.get());
        if current.iter().any(|report| report.value.is_some()) {
            let answer = (current, window);
            last_report.replace(Some((scope, answer.clone())));
            return Some(answer);
        }
        let keep_after_failure = active_read.with(|active| {
            active
                .as_ref()
                .is_some_and(|((_, input), manual)| *manual && input == &window)
        }) && current.iter().any(|report| report.failed);
        (keep_after_failure || current.iter().any(ReportTarget::pending))
            .then(|| {
                last_report.with(|previous| {
                    previous
                        .as_ref()
                        .filter(|(previous_scope, _)| previous_scope == &scope)
                        .map(|(_, answer)| answer.clone())
                })
            })
            .flatten()
    });
    let limit_data = computed(move || {
        limits_tab
            .get()
            .then(|| selected.with(|all| limits(all, &page.hidden.get(), limits_now.get())))
    });
    let sharing = computed(move || {
        !limits_tab.get()
            && !page.hidden.with(|h| h.contains("Codex"))
            && selected.with(|all| {
                all.iter()
                    .filter_map(|t| t.config.as_ref())
                    .flat_map(|c| &c.providers.0)
                    .any(|p| {
                        matches!(
                            p.auth.status,
                            t3_contracts::server::ServerProviderAuthStatus::Authenticated
                        ) && p.auth.subscription_sharing == Some(Some(true))
                    })
            })
    });
    let expanded_limits = signal(BTreeSet::new());
    let on_start_redeem: Rc<dyn Fn(String, ResetCreditChoice)> = {
        let runtime = client.clone();
        Rc::new(move |member_key: String, choice: ResetCreditChoice| {
            if redeem_busy.get_untracked() {
                return;
            }
            let target = ResetCreditTarget {
                environment_id: choice.environment_id.clone(),
                input: choice.input.clone(),
            };
            match runtime.bind_reset_credit(&target.environment_id, target.input.clone()) {
                Ok(binding) => {
                    pending_member.set(Some(member_key));
                    pending_reset.set(Some(PendingResetCredit {
                        choice,
                        target,
                        binding,
                    }));
                }
                Err(error) => {
                    if !crate::ui::toast::report_interrupted_write(&error) {
                        redeem_status.update(|statuses| {
                            statuses.insert(member_key, (true, error.to_string()));
                        });
                    }
                }
            }
        })
    };
    let on_confirm_redeem: Rc<dyn Fn(PendingResetCredit)> = {
        let runtime = client.clone();
        Rc::new(move |item: PendingResetCredit| {
            if redeem_busy.get_untracked() {
                return;
            }
            let member_key = pending_member.get_untracked().unwrap_or_default();
            let still_selected = page.metric.get_untracked() == "limits"
                && selected
                    .with_untracked(|all| all.iter().any(|t| t.id == item.target.environment_id));
            if !still_selected {
                crate::ui::toast::show_session_refusal();
                return;
            }
            redeem_busy.set(true);
            redeem_status.update(|statuses| {
                statuses.remove(&member_key);
            });
            let operation = runtime.consume_reset_credit(&item.binding, &item.target);
            let status_runtime = runtime.clone();
            reset_tasks.spawn(async move {
                let result = operation.await;
                redeem_busy.set(status_runtime.is_reset_credit_busy());
                match result {
                    Ok(reply) => {
                        let text = reply
                            .warning
                            .as_ref()
                            .and_then(Option::as_ref)
                            .map(|w| w.0.clone())
                            .unwrap_or_else(|| reset_credit_outcome_text(&reply.outcome));
                        redeem_status.update(|statuses| {
                            statuses.insert(member_key, (false, text));
                        });
                    }
                    Err(error) => {
                        if !crate::ui::toast::report_interrupted_write(&error) {
                            redeem_status.update(|statuses| {
                                statuses.insert(member_key, (true, error.to_string()));
                            });
                        }
                    }
                }
            });
        })
    };
    let reset_dialog = reset_credit_confirm_dialog(pending_reset, redeem_busy, on_confirm_redeem);
    let content = region(
        move || {
            let metric = page.metric.get();
            if selected.with(Vec::is_empty) {
                UsageContent::Empty {
                    no_connections: targets.with(Vec::is_empty),
                    limits: metric == "limits",
                }
            } else if let Some(data) = limit_data.get() {
                UsageContent::Limits(data)
            } else {
                UsageContent::Reports {
                    targets: status_targets.get(),
                    hidden: page.hidden.get(),
                    displayed: displayed.get(),
                    hourly: metric_hourly(&period.get()),
                    tokens: metric == "tokens",
                    by_time: page.by_time.get(),
                    sharing: sharing.get(),
                }
            }
        },
        move |content| {
            let (all, hidden, shown, hourly, tokens, sharing) = match content {
                UsageContent::Empty {
                    no_connections,
                    limits,
                } => {
                    return text(match (no_connections, limits) {
                        (true, true) => t("Connect an environment to see limits."),
                        (false, true) => t("Select an environment to see limits."),
                        (true, false) => t("Connect an environment to see usage."),
                        _ => t("Select an environment to see usage."),
                    })
                    .into_element();
                }
                UsageContent::Limits(limits) => {
                    return limit_view(
                        &runtime,
                        limits,
                        expanded_limits,
                        redeem_busy,
                        redeem_status,
                        on_start_redeem.clone(),
                    );
                }
                UsageContent::Reports {
                    targets,
                    hidden,
                    displayed,
                    hourly,
                    tokens,
                    sharing,
                    ..
                } => (targets, hidden, displayed, hourly, tokens, sharing),
            };
            let mut body = view().app_class(tw("flex flex-col gap-5"));
            for target in &all {
                let status = if !target.connected {
                    Some(t("This environment is not connected."))
                } else if !target.diagnostics {
                    Some(t(
                        "This connection does not have access to diagnostics and usage.",
                    ))
                } else if target.failed {
                    Some(t("This environment could not report usage."))
                } else if target.value.is_none() || target.loading {
                    Some(t("Updating…"))
                } else {
                    None
                };
                if let Some(status) = status {
                    body = body.child(text(if all.len() > 1 {
                        format!("{}: {status}", target.label)
                    } else {
                        status
                    }));
                }
            }
            let kept_window = shown
                .as_ref()
                .is_some_and(|(_, window)| *window != period.get_untracked());
            if all
                .iter()
                .any(|target| target.failed && (target.value.is_some() || kept_window))
            {
                body = body.child(text(t("Showing saved totals.")));
            }
            let dimmed = all.iter().any(ReportTarget::pending);
            if let Some((reports, window)) = shown {
                let data = merge(&answered(&reports), &hidden, None, metric_hourly(&window));
                if sharing {
                    let opener = crate::runtime::services::links::link_opener(&runtime);
                    body = body.child(
                        view()
                            .app_class(tw("flex flex-row items-center justify-between gap-2"))
                            .child(text(t("ChatGPT shared usage")))
                            .child(button(
                                ButtonContent::Label(t("Manage usage")),
                                ButtonVariant::GhostMuted,
                                ButtonSize::Xs,
                                || false,
                                move || opener.open("https://chatgpt.com/#settings/Usage"),
                            )),
                    );
                }
                body = body.child(
                    view()
                        .opacity(if dimmed { 0.5 } else { 1.0 })
                        .child(overview::overview(page, &data, &window, tokens)),
                );
            } else if dimmed {
                body = body.child(overview::loading(tokens, hourly));
            }
            body.into_element()
        },
    );
    let detail = region(
        move || {
            (
                page.model.get(),
                displayed.get(),
                page.hidden.get(),
                page.metric.get(),
            )
        },
        move |(model, shown, hidden, metric)| {
            let (all, period) = shown.filter(|_| metric != "limits")?;
            let reports = answered(&all);
            model.and_then(|(provider, model)| {
                let data = merge(
                    &reports,
                    &hidden,
                    Some((provider, &model)),
                    metric_hourly(&period),
                );
                data.models
                    .contains_key(&(provider, model.clone()))
                    .then(|| {
                        let total = merge(&reports, &hidden, None, metric_hourly(&period))
                            .totals
                            .cost;
                        overview::model_dialog(
                            page,
                            (provider, &model),
                            &data,
                            if total > 0.0 {
                                data.totals.cost / total
                            } else {
                                0.0
                            },
                            &period,
                            metric == "tokens",
                            on_price,
                        )
                    })
            })
        },
    );
    let price_dialog = prices::dialog_for(
        client.clone(),
        targets,
        page.selected,
        prices,
        price_model,
        page.price_refresh,
    );
    modal(
        view()
            .app_class(tw("flex min-h-0 min-w-0 flex-1 flex-col"))
            .child(header)
            .child(scroll_area(
                false,
                view()
                    .app_class(tw("mx-auto flex w-full max-w-6xl flex-col gap-8 p-5"))
                    .child(content),
            ))
            .child(detail)
            .child(price_dialog)
            .child(reset_dialog)
            .into_element(),
        can_close,
    )
}
fn metric_hourly(input: &UsageSummaryInput) -> bool {
    input.since_time.is_some()
}
#[derive(Clone, PartialEq)]
enum UsageContent {
    Empty {
        no_connections: bool,
        limits: bool,
    },
    Limits(Limits),
    Reports {
        targets: Vec<ReportTarget>,
        hidden: BTreeSet<String>,
        displayed: Option<(Vec<ReportTarget>, UsageSummaryInput)>,
        hourly: bool,
        tokens: bool,
        by_time: bool,
        sharing: bool,
    },
}
#[derive(Clone, PartialEq)]
struct ReportTarget {
    id: EnvironmentId,
    label: String,
    connected: bool,
    diagnostics: bool,
    value: Option<Rc<UsageSummary>>,
    loading: bool,
    failed: bool,
}
impl ReportTarget {
    fn pending(&self) -> bool {
        self.connected && self.diagnostics && !self.failed && (self.loading || self.value.is_none())
    }
}
fn answered(all: &[ReportTarget]) -> Vec<Report<'_>> {
    all.iter()
        .filter(|t| t.connected && t.diagnostics)
        .filter_map(|t| {
            Some(Report {
                id: &t.id.0,
                label: &t.label,
                summary: t.value.as_deref()?,
            })
        })
        .collect()
}
fn limit_view<P: Platform + Clone + 'static>(
    client: &ClientRuntime<P>,
    data: Limits,
    expanded: Signal<BTreeSet<(WindowKey, String)>>,
    redeem_busy: Signal<bool>,
    redeem_status: Signal<BTreeMap<String, (bool, String)>>,
    on_start_redeem: Rc<dyn Fn(String, ResetCreditChoice)>,
) -> AnyElement {
    let mut body = view().app_class(tw("flex flex-col gap-3"));
    if data.windows.is_empty() && data.links.is_empty() && data.notices.is_empty() {
        return text(t(
            "No provider on the selected environments reports subscription limits.",
        ))
        .into_element();
    }
    let mut last = String::new();
    for w in data.windows {
        if last != w.driver {
            body = body.child(text(w.driver.clone()).app_class(tw("text-sm font-medium")));
            last = w.driver;
        }
        let mut card = view()
            .app_class(tw("flex flex-col gap-2 rounded-lg border p-4"))
            .child(text(w.label))
            .child(
                view()
                    .app_class(tw("flex flex-row items-baseline gap-2"))
                    .child(
                        text(format!("{}%", w.remaining))
                            .app_class(tw("text-3xl font-semibold tabular-nums")),
                    )
                    .child(text(t("left"))),
            );
        let mut segments =
            view().app_class(tw("flex h-2 flex-row gap-0.5 overflow-hidden rounded-full"));
        for member in &w.accounts {
            segments = segments.child(
                view()
                    .flex_grow(member.capacity as f32)
                    .child(overview::meter(member.remaining / 100.0)),
            );
        }
        card = card.child(segments);
        for member in w.accounts {
            let key = (w.key.clone(), member.key.clone());
            let toggle = key.clone();
            let on_start_redeem = on_start_redeem.clone();
            let details = region(
                move || expanded.with(|open| open.contains(&key)),
                move |open| {
                    open.then(|| {
                        let member_key = member.key.clone();
                        let can_redeem = member.can_redeem;
                        let mut credits_row = view().app_class(tw("flex flex-col gap-1"));
                        if !member.reset_credits.is_empty() {
                            for choice in &member.reset_credits {
                                let choice = choice.clone();
                                let summary = choice.summary.clone();
                                let available = choice.available_count > 0;
                                let on_redeem = on_start_redeem.clone();
                                let status_member = member_key.clone();
                                let action_label = if choice.action_label == "Use" {
                                    t("Use")
                                } else {
                                    t("Use reset")
                                };
                                let btn = available.then(|| {
                                    let choice_for_click = choice.clone();
                                    let label = action_label.clone();
                                    region(
                                        move || redeem_busy.get(),
                                        move |busy| {
                                            let choice_for_click = choice_for_click.clone();
                                            let on_redeem = on_redeem.clone();
                                            let status_member = status_member.clone();
                                            button(
                                                ButtonContent::Label(if busy {
                                                    t("Using…")
                                                } else {
                                                    label.clone()
                                                }),
                                                ButtonVariant::Outline,
                                                ButtonSize::Xs,
                                                move || busy || !can_redeem,
                                                move || {
                                                    on_redeem(
                                                        status_member.clone(),
                                                        choice_for_click.clone(),
                                                    )
                                                },
                                            )
                                        },
                                    )
                                });
                                credits_row = credits_row.child(
                                    view()
                                        .app_class(tw("flex flex-row items-center gap-2"))
                                        .child(text(summary))
                                        .child(btn),
                                );
                            }
                        } else if member.credits > 0 {
                            credits_row = credits_row
                                .child(text(tr(
                                    "{count} reset credits banked",
                                    &[("count", Value::Int(member.credits as i64))],
                                )))
                                .child(button(
                                    ButtonContent::Label(t("Use reset")),
                                    ButtonVariant::Outline,
                                    ButtonSize::Xs,
                                    || true,
                                    || {},
                                ));
                        }
                        let status_key = member_key.clone();
                        let status_line = region(
                            move || redeem_status.with(|all| all.get(&status_key).cloned()),
                            move |status| {
                                status.map(|(is_error, message)| {
                                    text(message)
                                        .role(if is_error {
                                            AccessibilityRole::Alert
                                        } else {
                                            AccessibilityRole::None
                                        })
                                        .app_class(if is_error {
                                            tw("text-xs text-destructive")
                                        } else {
                                            tw("text-xs text-muted-foreground")
                                        })
                                })
                            },
                        );
                        view()
                            .app_class(tw("flex flex-col gap-1 px-2 text-xs text-muted-foreground"))
                            .child(member.plan.as_ref().map(|plan| {
                                text(tr("Plan {plan}", &[("plan", Value::Text(plan.clone()))]))
                            }))
                            .child(member.source_label.as_ref().map(|source| {
                                text(tr(
                                    "Via {source}",
                                    &[("source", Value::Text(source.clone()))],
                                ))
                            }))
                            .child((!member.environments.is_empty()).then(|| {
                                text(tr(
                                    "Signed in {environments}",
                                    &[(
                                        "environments",
                                        Value::Text(member.environments.join(", ")),
                                    )],
                                ))
                            }))
                            .child(credits_row)
                            .child(status_line)
                            .child(member.reset.clone().map(text))
                            .child(
                                (member.reset.is_some() && member.restores_percent > 0.).then(
                                    || {
                                        text(tr(
                                            "+{percent}% of pool",
                                            &[("percent", Value::Float(member.restores_percent))],
                                        ))
                                    },
                                ),
                            )
                            .child(member.time_remaining.map(|time| {
                                text(tr(
                                    "{percent}% time remaining",
                                    &[("percent", Value::Float(time))],
                                ))
                            }))
                    })
                },
            );
            card = card
                .child(
                    view()
                        .app_class(tw("flex flex-row items-center gap-2"))
                        .child(button(
                            ButtonContent::Label(member.name),
                            ButtonVariant::Ghost,
                            ButtonSize::Xs,
                            || false,
                            move || {
                                expanded.update(|open| {
                                    if !open.remove(&toggle) {
                                        open.insert(toggle.clone());
                                    }
                                });
                            },
                        ))
                        .child(text(format!(
                            "{}%",
                            t3_i18n::display::format_count(member.remaining)
                        ))),
                )
                .child(details);
        }
        for name in w.zero_caps {
            card = card.child(text(tr("{name} · $0 cap", &[("name", Value::Text(name))])));
        }
        body = body.child(card);
    }
    for link in data.links {
        let description = if link.url == "https://chatgpt.com/#settings/Usage" {
            Some(t("View usage in ChatGPT with your connected account."))
        } else {
            link.message
        };
        body = body
            .child(text(link.label))
            .child(text(link.accounts.join(", ")))
            .child(description.map(text));
        if let Some(url) = client.external_link(&link.url) {
            let opener = crate::runtime::services::links::link_opener(client);
            body = body.child(button(
                ButtonContent::Label(t("Manage usage")),
                ButtonVariant::GhostMuted,
                ButtonSize::Xs,
                || false,
                move || opener.open(url.clone()),
            ));
        }
    }
    for notice in data.notices {
        body = body.child(text(notice));
    }
    body.into_element()
}
