//! Port of apps/web/src/components/chat/SubagentTooltipContent.tsx SubagentTooltipContent.

use std::rc::Rc;

use futures::StreamExt;
use nsh_core::prelude::*;
use t3_client::store::Scope;
use t3_client::thread_views::messages_timeline::MessagesTimelineRow;
use t3_client::thread_views::subagent_inspector::{
    Speed, format_model_slug_name, inspector_metadata, inspector_traits,
};
use t3_client::thread_views::threads::subagent_display::{
    MetadataInput, format_subagent_display_title, subagent_detail_preview,
};
use t3_client::thread_views::threads::{
    execution::{
        ProviderSubagentStatus, derive_provider_subagent_status, derive_reported_model_selection,
    },
    execution_presentation::{format_model_selection_effort, format_provider_subagent_status},
    subagent_runtime::{RuntimeSubagent, RuntimeSubagentKind, workflow_member_model_selection},
};
use t3_client::thread_views::timeline_events::{self, AgentTiming, resolved_id};
use t3_client::types::ThreadKey;
use t3_contracts::orchestration_v2::{
    AppThreadLineageRelationshipToParent, ExecutionNodeStatus, OrchestrationV2CreationSource,
    OrchestrationV2ProjectedTurnItem, OrchestrationV2Subagent, OrchestrationV2ThreadShell,
    OrchestrationV2TurnItem, OrchestrationV2TurnItemStatus as Status, SubagentOrigin,
};
use t3_contracts::server::ServerConfig;
use t3_contracts::{
    model_selection::ModelSelection, provider_instance::ProviderInstanceId, wire::WireDateTime,
};

use super::rows::events::{EventRow, EventRowContext, TimelineRow, v2_event_timeline_row};
use crate::i18n::{Text, t};
use crate::runtime::{Shared, rt};
use crate::theme::{cn, tw};
use crate::ui::icon::{Icon, icon_with_class, provider_icon};
use crate::ui::middle_truncate::{Font, Options, middle_truncate_with_font};
use crate::ui::tooltip::{TooltipOptions, Variant, tooltip, tooltip_create_handle};

use crate::runtime::tasks::watch;

#[derive(Clone, Debug)]
pub struct SubagentRow {
    pub event: EventRow,
}

impl SubagentRow {
    pub fn from_row(row: &MessagesTimelineRow) -> Option<Self> {
        let event = EventRow::from_row(row)?;
        matches!(
            event.projected_item.item,
            OrchestrationV2TurnItem::Subagent(_)
        )
        .then_some(Self { event })
    }
}

/// Uses TL-EVENTS' canonical rows, keyed disclosure state and environment-scoped navigation.
pub fn subagent_timeline_row(row: TimelineRow, context: EventRowContext) -> impl IntoElement {
    let filtered = computed(move || row.get().filter(|row| SubagentRow::from_row(row).is_some()));
    v2_event_timeline_row(filtered, context)
}

/// TL-EVENTS passes the canonical projected item so both standalone and grouped links own a hint.
pub fn v2_lifecycle_projected_row(
    item: Rc<OrchestrationV2ProjectedTurnItem>,
    resource_summary: bool,
    context: &EventRowContext,
) -> AnyElement {
    let body = super::rows::events::v2_lifecycle_row(&item.item, resource_summary, context);
    if let OrchestrationV2TurnItem::Subagent(agent) = &item.item
        && let Some(parent) = context.agent_parent(agent)
    {
        with_subagent_tooltip(parent, item, body).into_element()
    } else {
        body
    }
}

/// Port of V2LifecycleRow.tsx SubagentTimelineTooltip. Construct only while the hint is open.
pub fn subagent_timeline_tooltip(
    parent: ThreadKey,
    item: Rc<OrchestrationV2ProjectedTurnItem>,
) -> impl IntoElement {
    let thread = rt().store.thread(parent.clone());
    let fallback = item.clone();
    let agent = computed(move || {
        thread.with(|thread| {
            let OrchestrationV2TurnItem::Subagent(item) = &item.item else {
                return None;
            };
            thread
                .as_ref()?
                .subagents
                .iter()
                .find(|agent| agent.id == item.subagent_id)
                .cloned()
                .map(Shared)
        })
    });
    dynamic(move || {
        let source = agent.get().map_or_else(
            || InspectorSource::Item(fallback.clone()),
            |agent| InspectorSource::Live(agent.0),
        );
        untracked(|| inspector_content(parent.clone(), source).into_element())
    })
}

/// Fitted native host: Button does not expose NSH's tooltip behavior.
pub fn with_subagent_tooltip(
    parent: ThreadKey,
    item: Rc<OrchestrationV2ProjectedTurnItem>,
    child: impl IntoElement,
) -> impl IntoElement {
    let handle = tooltip_create_handle();
    view()
        .app_class(tw("w-full min-w-0"))
        .tooltip(tooltip(
            handle,
            TooltipOptions {
                variant: Variant::Glass,
                delay: Some(200.0),
                ..Default::default()
            },
            dynamic(move || {
                handle.is_open().then(|| {
                    untracked(|| {
                        subagent_timeline_tooltip(parent.clone(), item.clone()).into_element()
                    })
                })
            }),
        ))
        .child(child)
}

/// The inspector owns provider/project reads, traits, workspace facts, detail and timing.
pub fn subagent_tooltip_content(
    parent: ThreadKey,
    agent: Rc<OrchestrationV2Subagent>,
) -> impl IntoElement {
    inspector_content(parent, InspectorSource::Live(agent))
}

#[derive(Clone)]
enum InspectorSource {
    Live(Rc<OrchestrationV2Subagent>),
    Item(Rc<OrchestrationV2ProjectedTurnItem>),
}

struct InspectorAgent<'a> {
    title: Option<&'a str>,
    model: Option<&'a str>,
    selection: Option<&'a ModelSelection>,
    child: Option<&'a str>,
    instance: Option<&'a str>,
    driver: &'a str,
    origin: &'a SubagentOrigin,
    status: &'a Status,
    result: Option<&'a str>,
    progress: Option<&'a str>,
    started_at: Option<&'a WireDateTime>,
    completed_at: Option<&'a WireDateTime>,
}

impl InspectorSource {
    fn agent(&self) -> Option<InspectorAgent<'_>> {
        Some(match self {
            Self::Live(a) => InspectorAgent {
                title: a.title.as_deref(),
                model: a.model.as_deref(),
                selection: a.model_selection.as_ref().and_then(Option::as_ref),
                child: a.child_thread_id.as_ref().and_then(resolved_id),
                instance: resolved_id(&a.provider_instance_id),
                driver: &a.driver.0,
                origin: &a.origin,
                status: &a.status,
                result: a.result.as_deref(),
                progress: a.progress.as_ref().and_then(Option::as_deref),
                started_at: a.started_at.as_ref(),
                completed_at: a.completed_at.as_ref(),
            },
            Self::Item(row) => {
                let OrchestrationV2TurnItem::Subagent(a) = &row.item else {
                    return None;
                };
                InspectorAgent {
                    title: a.title.as_deref(),
                    model: None,
                    selection: None,
                    child: a.child_thread_id.as_ref().and_then(resolved_id),
                    instance: resolved_id(&a.provider_instance_id),
                    driver: &a.driver.0,
                    origin: &a.origin,
                    status: &a.status,
                    result: a.result.as_deref(),
                    progress: a.progress.as_ref().and_then(Option::as_deref),
                    started_at: a.started_at.as_ref(),
                    completed_at: a.completed_at.as_ref(),
                }
            }
        })
    }
}

fn inspector_content(parent: ThreadKey, source: InspectorSource) -> impl IntoElement {
    let shell = rt().store.shell(parent.environment.clone());
    let config = environment_config(parent.clone());
    dynamic(move || {
        let shell = shell.get();
        let config = config.get();
        untracked(|| inspector_view(&parent, &source, shell.as_deref(), config.as_deref()))
    })
}

fn inspector_view(
    parent: &ThreadKey,
    source: &InspectorSource,
    shell: Option<&t3_client::state::sharing::SharedShellSnapshot>,
    config: Option<&ServerConfig>,
) -> AnyElement {
    let Some(agent) = source.agent() else {
        return view().into_element();
    };
    inspector_agent_view(parent, agent, None, shell, config)
}

/// ThreadRelationshipsControl and ThreadLineageWorkflowRow use the same content as the timeline
/// inspector. Lineage has already reconciled a subagent with subsequent work in its child thread.
pub(crate) fn relationship_subagent_card(
    parent: ThreadKey,
    read: impl Fn() -> Option<(String, RuntimeSubagent, Rc<OrchestrationV2Subagent>)> + 'static,
) -> AnyElement {
    let shell = rt().store.shell(parent.environment.clone());
    let config = environment_config(parent.clone());
    dynamic(move || {
        let (title, runtime, projected) = read()?;
        let shell = shell.get();
        let config = config.get();
        let source = InspectorSource::Live(projected);
        let member = runtime.kind == RuntimeSubagentKind::WorkflowAgent;
        let member_selection = member
            .then(|| {
                workflow_member_model_selection(
                    &runtime,
                    ProviderInstanceId(source.agent()?.instance?.to_owned()),
                )
            })
            .flatten();
        let mut agent = source.agent()?;
        agent.model = runtime.model.as_deref();
        agent.status = &runtime.status;
        agent.result = runtime.result.as_deref().or(runtime.error.as_deref());
        agent.progress = runtime.progress.as_deref();
        agent.started_at = runtime.started_at.as_ref();
        agent.completed_at = runtime.completed_at.as_ref();
        if member {
            // Workflow member tooltips use the coordinator's provider and the member's selection.
            // The web passes no workspace to these tooltips.
            agent.selection = member_selection.as_ref();
            agent.origin = &SubagentOrigin::ProviderNative;
            agent.child = None;
        }
        Some(untracked(|| {
            view()
                .test_id("subagent-hover-card")
                .child(inspector_agent_view(
                    &parent,
                    agent,
                    Some(&title),
                    shell.as_deref(),
                    config.as_deref(),
                ))
        }))
    })
    .into_element()
}

fn inspector_agent_view(
    parent: &ThreadKey,
    agent: InspectorAgent<'_>,
    title: Option<&str>,
    shell: Option<&t3_client::state::sharing::SharedShellSnapshot>,
    config: Option<&ServerConfig>,
) -> AnyElement {
    let parent_thread =
        shell.and_then(|shell| shell.threads.iter().find(|t| t.id.0 == parent.thread.0));
    let child_id = agent.child;
    let child = shell.and_then(|shell| {
        shell
            .threads
            .iter()
            .find(|t| Some(t.id.0.as_str()) == child_id)
    });
    let parent_project = shell.and_then(|shell| {
        shell
            .projects
            .iter()
            .find(|p| parent_thread.is_some_and(|t| t.project_id == p.id))
    });
    let child_project = shell.and_then(|shell| {
        shell
            .projects
            .iter()
            .find(|p| child.is_some_and(|t| t.project_id == p.id))
    });
    let instance = agent.instance;
    let provider = config.and_then(|config| {
        config
            .providers
            .0
            .iter()
            .find(|p| Some(p.instance_id.0.as_str()) == instance)
    });
    let selection = agent.selection.or_else(|| {
        (*agent.origin == SubagentOrigin::AppOwned)
            .then(|| child.map(|t| &t.model_selection))
            .flatten()
    });
    let metadata = inspector_metadata(MetadataInput {
        model: agent.model,
        selection,
        provider,
        parent_thread: parent_thread.map(|t| t.as_ref()),
        child_thread: child.map(|t| t.as_ref()),
        parent_project: parent_project.map(|p| p.as_ref()),
        child_project: child_project.map(|p| p.as_ref()),
    });
    let title = title
        .map(|title| Text::content(title.to_owned()))
        .or_else(|| child.map(|t| Text::content(format_subagent_display_title(&t.title))))
        .or_else(|| {
            agent
                .title
                .map(|title| Text::content(format_subagent_display_title(title)))
        })
        .unwrap_or_else(|| Text::from("Subagent"));
    let traits = inspector_traits(
        selection,
        metadata.model_slug.as_deref(),
        provider,
        instance.unwrap_or_default(),
    );
    let visual = config.and_then(|c| timeline_events::provider_visual(c, instance?));
    let model_label = if metadata.model_slug.as_deref().is_none_or(str::is_empty) {
        Text::client_key(metadata.model_label)
    } else {
        Text::content(metadata.model_label)
    };
    let instance_name = visual
        .as_ref()
        .filter(|visual| visual.show_badge)
        .map(|visual| visual.display_name.clone());
    let driver = provider.map_or(agent.driver, |p| p.driver.0.as_str());
    let mut model = view()
        .app_class(tw(
            "inline-flex min-w-0 items-center gap-1 text-foreground/75",
        ))
        .child(
            text(move || {
                let label = model_label.resolve();
                instance_name.as_ref().map_or_else(
                    || label.clone(),
                    |name| SharedString::from(format!("{label} · {name}")),
                )
            })
            .app_class(tw("min-w-0 truncate")),
        );
    if traits.effort.is_some() || traits.speed.is_some() {
        model = model.child(
            view()
                .app_class(tw("inline-flex shrink-0 items-center gap-1"))
                .child(
                    traits
                        .effort
                        .as_ref()
                        .map(|_| text(SharedString::from(" · "))),
                )
                .child(traits.speed.map(|speed| {
                    view()
                        .label(move || match speed {
                            Speed::Fast => t("Fast mode on"),
                            Speed::Ultrafast => t("Ultrafast mode on"),
                        })
                        .child(match speed {
                            Speed::Fast => icon_with_class(
                                Icon::Zap,
                                "size-3 shrink-0 fill-current opacity-80",
                            )
                            .into_element(),
                            Speed::Ultrafast => ultrafast_icon().into_element(),
                        })
                }))
                .child(traits.effort.map(|effort| text(SharedString::from(effort)))),
        );
    }
    let glyph = if timeline_events::active(agent.status) {
        Icon::CircleDashed
    } else if *agent.status == Status::Failed {
        Icon::CircleX
    } else if *agent.status == Status::Completed {
        Icon::Check
    } else {
        Icon::CircleDashed
    };
    let label = status_key(agent.status);
    let timing = AgentTiming {
        status: agent.status.clone(),
        started_at: agent.started_at.cloned(),
        completed_at: agent.completed_at.cloned(),
    };
    let mut details = view()
        .app_class(tw("grid gap-1.5 pl-0.5 text-xs text-muted-foreground"))
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center gap-2"))
                .child(provider_instance_icon(driver, visual.as_ref()))
                .child(model),
        )
        .child(
            view()
                .app_class(tw("flex min-w-0 items-center justify-between gap-4"))
                .child(
                    view()
                        .app_class(tw(&cn([
                            Some(
                                "inline-flex items-center gap-1 rounded-sm font-medium capitalize",
                            ),
                            Some(status_class(agent.status)),
                        ])))
                        .child(icon_with_class(glyph, "size-3 shrink-0"))
                        .child(text(move || Text::client_key(label).resolve())),
                )
                .child(subagent_elapsed(timing, parent.environment.clone(), false)),
        );
    for (label, value) in metadata.workspace {
        details = details.child(
            view()
                .app_class(tw("flex min-w-0 items-center gap-2"))
                .label(move || Text::client_key(label).resolve())
                .child(icon_with_class(
                    if label == "Branch" {
                        Icon::GitBranch
                    } else {
                        Icon::Folder
                    },
                    "size-3 shrink-0",
                ))
                .child(truncated(value)),
        );
    }
    if let Some(preview) = subagent_detail_preview(agent.status, agent.result, agent.progress) {
        details = details.child(
            view()
                .app_class(tw("flex min-w-0 items-center gap-2"))
                .child(icon_with_class(Icon::Terminal, "size-3 shrink-0"))
                .child(truncated(preview)),
        );
    }
    thread_hover_card(title, details).into_element()
}

/// Port of apps/web/src/components/ThreadHoverCard.tsx ThreadHoverCard.
fn thread_hover_card(title: Text, children: impl IntoElement) -> impl IntoElement {
    view()
        .app_class(tw("flex min-w-0 max-w-80 flex-col gap-2 px-1 py-2"))
        .child(text(move || title.resolve()).app_class(tw(
            "min-w-0 truncate text-xs leading-tight font-medium text-foreground",
        )))
        .child(children)
}

/// ChatView's ProviderSubagentBar and composer use the same thread condition.
pub(super) fn provider_subagent_thread(
    key: &ThreadKey,
) -> Memo<Option<OrchestrationV2ThreadShell>> {
    let id = key.thread.clone();
    rt().store
        .shell_state(key.environment.clone(), move |shell| {
            let shell = shell?.snapshot.as_ref()?;
            shell
                .threads
                .iter()
                .chain(&shell.archived_threads)
                .find(|thread| {
                    thread.id == id
                        && thread.creation_source == OrchestrationV2CreationSource::Provider
                        && thread.lineage.relationship_to_parent
                            == Some(AppThreadLineageRelationshipToParent::Subagent)
                })
                .cloned()
        })
}

/// ProviderSubagentBar.tsx, mounted at the foot of the provider-native child's timeline.
pub(super) fn provider_subagent_bar(key: ThreadKey) -> impl IntoElement {
    let native = provider_subagent_thread(&key);
    when(
        move || native.with(Option::is_some),
        move || native_subagent_bar_content(key.clone(), native),
    )
}

fn native_subagent_bar_content(
    key: ThreadKey,
    native: Memo<Option<OrchestrationV2ThreadShell>>,
) -> impl IntoElement {
    let config = environment_config(key.clone());
    let projection = rt().store.thread(key.clone());
    let status = computed(move || derive_provider_subagent_status(&projection.get()?.source()));
    let nav = crate::state::nav::navigator();
    dynamic(move || {
        let thread = native.get()?;
        let config = config.get();
        let key = key.clone();
        let selection = &thread.model_selection;
        let provider = config.as_ref().and_then(|config| {
            config
                .providers
                .0
                .iter()
                .find(|provider| provider.instance_id == selection.instance_id)
        });
        let model = provider
            .and_then(|provider| {
                t3_client::view_logic::chat_view::resolve_selectable_model(
                    &provider.driver.0,
                    Some(&selection.model),
                    &provider.models,
                )
                .map(|model| timeline_events::display_model_name(model, Some(&provider.driver.0)))
            })
            .unwrap_or_else(|| format_model_slug_name(&selection.model));
        let reported = projection.with(|projection| {
            derive_reported_model_selection(&projection.as_ref()?.source()).cloned()
        });
        let effort = format_model_selection_effort(
            selection,
            provider.map_or(&[], |provider| provider.models.as_slice()),
            reported.as_ref(),
        );
        let visual = config
            .as_ref()
            .and_then(|config| timeline_events::provider_visual(config, &selection.instance_id.0));
        let parent = thread.lineage.parent_thread_id.map(|thread| ThreadKey {
            environment: key.environment.clone(),
            thread,
        });
        Some(untracked(|| {
            let width = signal(f32::INFINITY);
            let model_description = effort
                .as_ref()
                .map_or_else(|| model.clone(), |effort| format!("{model}, {effort}"));
            view()
                .test_id("provider-subagent-bar")
                .app_class(tw("flex min-h-12 shrink-0 items-center gap-3 rounded-2xl py-2 ps-5 pe-2 text-sm"))
                .on_layout(move |bounds: &Bounds<Points>| width.set(bounds.size.width.0))
                .child(view().app_class(move || Some(tw(if width.get() <= 560.0 {
                    "flex min-w-0 flex-1 flex-col items-start gap-0.5"
                } else {
                    "flex min-w-0 flex-1 flex-row items-center gap-3"
                })))
                    .child(view().app_class(tw("flex min-w-0 max-w-full items-center gap-2"))
                        .child(visual.as_ref().map(|visual| provider_instance_icon(&visual.driver, Some(visual))))
                        .child(text(model).app_class(tw("min-w-0 truncate font-medium text-foreground")))
                        .child(effort.map(|effort| text(effort).app_class(tw("shrink-0 text-muted-foreground")))))
                    .child(dynamic(move || {
                        let status = status.get();
                        let environment = key.environment.clone();
                        untracked(|| provider_subagent_bar_status(status, environment))
                    })))
                .label(move || {
                    let without_elapsed = status.get().map(|mut status| {
                        status.started_at = None;
                        status
                    });
                    let status = provider_subagent_status_label(without_elapsed.as_ref(), 0);
                    crate::i18n::tr("{model} subagent: {status}", &[
                        ("model", crate::i18n::Value::Text(model_description.clone())),
                        ("status", crate::i18n::Value::Text(status)),
                    ])
                })
                .child(when(move || width.get() > 640.0, || {
                    text(t("Runs on its own")).app_class(tw("shrink-0 text-muted-foreground"))
                }))
                .child(parent.map(|parent| {
                    nsh_base::button()
                        .accessibility_label(t("Open parent"))
                        .app_class(tw("flex shrink-0 items-center gap-1 rounded-md px-2 py-1 hover:bg-accent focus-visible:ring-2"))
                        .child(icon_with_class(Icon::CornerLeftUp, "size-4"))
                        .child(when(move || width.get() > 320.0, || text(t("Open parent"))))
                        .on_press(move || nav.open(crate::state::nav::Route::Thread(parent.clone())))
                }))
        }))
    })
}

fn provider_subagent_status_label(status: Option<&ProviderSubagentStatus>, now: i64) -> String {
    format_provider_subagent_status(
        status,
        now,
        |time| t3_client::time::epoch_ms(&time.0),
        |ms| t3_client::view_logic::session::timestamps::format_duration(ms as f64),
    )
}

fn provider_subagent_bar_status(
    status: Option<ProviderSubagentStatus>,
    environment: t3_client::types::EnvironmentId,
) -> impl IntoElement {
    let live = status.as_ref().is_some_and(|status| {
        status.started_at.is_some()
            && matches!(
                status.status,
                ExecutionNodeStatus::Pending
                    | ExecutionNodeStatus::Running
                    | ExecutionNodeStatus::Waiting
            )
    });
    let now = subagent_elapsed_clock(environment, live);
    text(move || provider_subagent_status_label(status.as_ref(), now.get()))
        .accessible(false)
        .app_class(tw(
            "min-w-0 max-w-full truncate text-muted-foreground tabular-nums",
        ))
}

#[cfg(test)]
thread_local! {
    static LIVE_ELAPSED_TIMERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn live_elapsed_timers() -> usize {
    LIVE_ELAPSED_TIMERS.get()
}

#[cfg(test)]
struct ElapsedTimerProbe;

#[cfg(test)]
impl ElapsedTimerProbe {
    fn new() -> Self {
        LIVE_ELAPSED_TIMERS.set(live_elapsed_timers() + 1);
        Self
    }

    fn tick(&self) {}
}

#[cfg(test)]
impl Drop for ElapsedTimerProbe {
    fn drop(&mut self) {
        LIVE_ELAPSED_TIMERS.set(live_elapsed_timers() - 1);
    }
}

/// Port of AgentElapsed.tsx: only the visible live label ticks, using the destination's clock.
pub(crate) fn subagent_elapsed(
    agent: AgentTiming,
    environment: t3_client::types::EnvironmentId,
    compact: bool,
) -> impl IntoElement {
    let live = agent.started_at.is_some() && timeline_events::active(&agent.status);
    let now = subagent_elapsed_clock(environment, live);
    text(move || {
        let now = now.get();
        let label = if compact {
            timeline_events::subagent_elapsed_seconds(&agent, now)
                .map(format_compact_elapsed_seconds)
        } else {
            timeline_events::subagent_elapsed(&agent, now)
        };
        SharedString::from(label.unwrap_or_default())
    })
    .app_class(tw("tabular-nums"))
}

fn subagent_elapsed_clock(environment: t3_client::types::EnvironmentId, live: bool) -> Signal<i64> {
    let connection = rt().backend().history_connection(&environment);
    let read = move || {
        let local = nsh_core::time::unix_ms() as i64;
        connection
            .as_ref()
            .and_then(|client| client.session())
            .map_or(local, |session| {
                session.to_server_clock(local as f64) as i64
            })
    };
    let now = signal(if live { read() } else { 0 });
    if live {
        #[cfg(test)]
        let probe = ElapsedTimerProbe::new();
        set_interval(std::time::Duration::from_secs(1), move || {
            #[cfg(test)]
            probe.tick();
            now.set(read());
        });
    }
    now
}

pub(crate) fn format_compact_elapsed_seconds(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let minutes = seconds / 60;
    if seconds < 60 {
        format!("{seconds}s")
    } else if minutes < 60 {
        format!("{minutes}m")
    } else {
        let hours = minutes / 60;
        let tenths = minutes / 6 % 10;
        if hours < 10 && tenths > 0 {
            format!("{hours}.{tenths}h")
        } else {
            format!("{hours}h")
        }
    }
}

/// Port of components/Icons.tsx UltrafastIcon.
fn ultrafast_icon() -> impl IntoElement {
    svg(nsh_core::element::ImageSrc::svg_markup(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><path d="m17 2-10 12h7l-1 8 10-12h-7l1-8Z" opacity="0.4"/><path d="m11 2-10 12h7l-1 8 10-12h-7l1-8Z"/></svg>"#))
        .accessible(false)
        .app_class(tw("size-3 shrink-0 fill-current opacity-80"))
}

/// Port of ProviderInstanceIcon.tsx, the tooltip's badgeContent="none"/12px branch.
fn provider_instance_icon(
    driver: &str,
    visual: Option<&timeline_events::ProviderVisual>,
) -> AnyElement {
    let name = visual.map_or(driver, |v| v.display_name.as_str());
    // At 12px the custom tile's container query hides the protocol mark and second initial.
    let glyph = if driver == "openaiCompatible" {
        view().accessible(false)
            .app_class(tw("relative flex size-3 shrink-0 items-center justify-center rounded-md border bg-card text-4xs font-semibold leading-none text-foreground grayscale opacity-60"))
            .child(text(SharedString::from(t3_client::services::providers::provider_instance_initials(name).chars().take(1).collect::<String>())))
            .into_element()
    } else {
        provider_icon(driver, name, "size-3 shrink-0 grayscale opacity-60").into_element()
    };
    // isolate has no NSH meaning; subtree accent variables become the same typed badge fill.
    let mut root = view()
        .accessible(false)
        .app_class(tw(
            "relative z-30 inline-flex shrink-0 items-center justify-center overflow-visible",
        ))
        .child(glyph);
    if driver != "openaiCompatible"
        && let Some(visual) = visual.filter(|v| v.show_badge)
        && let Some(accent) = visual
            .accent
            .as_ref()
            .and_then(|s| s.strip_prefix('#'))
            .and_then(|s| u32::from_str_radix(s, 16).ok())
    {
        root = root.child(view()
            .app_class(tw("pointer-events-none absolute right-0 bottom-0 z-10 flex h-2 min-w-2 items-center justify-center rounded-full border px-0 text-4xs font-semibold leading-none shadow-sm"))
            .border_color(move || crate::theme::palette().card)
            .bg(AdaptiveColor::rgb(accent, accent)));
    }
    root.into_element()
}

fn truncated(value: String) -> impl IntoElement {
    middle_truncate_with_font(
        move || SharedString::from(value.clone()),
        Options {
            show_title: false,
            ..Default::default()
        },
        // NSH has no computed inherited font; text-xs in the source is 12px.
        || Font {
            size: 12.0,
            ..Default::default()
        },
    )
}

fn environment_config(parent: ThreadKey) -> Memo<Option<Shared<ServerConfig>>> {
    let store = rt().store.store();
    let mut changes = store.subscribe_environment(&parent.environment);
    let read = move || {
        store
            .snapshot()
            .environments
            .get(&parent.environment)
            .and_then(|e| e.config.clone())
            .map(Shared)
    };
    let config = signal(read());
    watch(async move {
        while let Some(change) = changes.next().await {
            if change
                .scopes
                .iter()
                .any(|scope| matches!(scope, Scope::All | Scope::Environment(_)))
            {
                config.set(read());
            }
        }
    });
    computed(move || config.get())
}

fn status_key(status: &Status) -> &'static str {
    match status {
        Status::Pending => "pending",
        Status::Running => "running",
        Status::Waiting => "waiting",
        Status::Idle => "idle",
        Status::Completed => "completed",
        Status::Failed => "failed",
        Status::Cancelled => "cancelled",
        Status::Interrupted => "interrupted",
    }
}

fn status_class(status: &Status) -> &'static str {
    match status {
        Status::Pending | Status::Running | Status::Waiting => "text-info",
        Status::Failed => "text-error",
        Status::Completed => "text-success",
        _ => "text-muted-foreground",
    }
}
