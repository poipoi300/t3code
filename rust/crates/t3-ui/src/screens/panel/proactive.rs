//! Observes web's proactive PR and diff transitions at the thread workspace.

use std::{collections::BTreeMap, rc::Rc};

use futures::{StreamExt, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    state::pull_requests::{legacy_key, normalize_key},
    thread_views::{
        composer::preferences::SettingsHydration,
        threads::{
            checkpoints::checkpoint_file_totals,
            execution::{derive_latest_thread_run, derive_thread_structure_runtime},
        },
    },
    types::ThreadKey,
    view_logic::{
        chat_view::{
            CheckpointDiff, ProactivePanelObservation, ProactiveTurnDiffAction, RightPanelSurface,
            observe_proactive_panel_user_choice, resolve_proactive_turn_diff_action,
            should_open_proactive_pull_request, should_open_proactive_turn_diff,
            should_retarget_thread_pull_request_panel,
        },
        shell::navigation::legacy_thread_key,
    },
    workspace::pr_views::detail::thread_panel::{
        should_open_proactively, supports_pull_request_detail,
    },
};
use t3_contracts::{
    base_schemas::RunId,
    orchestration_v2::{CheckpointStatus, OrchestrationV2RunStatus, OrchestrationV2ThreadShell},
    orchestration_v2_id_table::IdOrIndex,
    thread_pull_request::{ThreadLinkedPullRequest, ThreadPullRequestLinkSource},
};

use super::{Panel, PanelHost, PanelRegistration, Surface, SurfaceContent, SurfaceKind};
use crate::{
    runtime::tasks::{TaskOwner, watch},
    ui::panel::PanelLayout,
};

type RepositoryStatus = dyn Fn(ThreadKey) -> LocalBoxStream<'static, Option<bool>>;

#[derive(Clone)]
struct Inputs {
    enabled: Signal<Option<bool>>,
    repository: Rc<RepositoryStatus>,
    pull_requests: Rc<dyn Fn(ThreadKey) -> AnyElement>,
}

pub(crate) fn bind<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) {
    let prefs = client.composer_preferences();
    let enabled = signal(None);
    let mut changes = prefs.changes();
    watch(async move {
        loop {
            enabled.set(
                (prefs.hydration() == SettingsHydration::Ready)
                    .then(|| prefs.snapshot().proactive_panels_enabled),
            );
            if changes.next().await.is_none() {
                break;
            }
        }
    });
    let diff = client.diff_panel();
    let client = client.clone();
    provide_context(Inputs {
        enabled,
        repository: Rc::new(move |key| diff.watch_repository_status(key)),
        pull_requests: Rc::new(move |thread| {
            super::details::pull_requests::panel_rows(client.clone(), thread)
        }),
    });
}

#[derive(Clone, Default)]
struct ObservedPullRequests(BTreeMap<ThreadKey, ThreadLinkedPullRequest>);

pub(super) fn forget(key: &ThreadKey) {
    global::<ObservedPullRequests>().update(|observed| {
        observed.0.remove(key);
    });
}

#[derive(Clone, Default, PartialEq)]
struct PullRequests {
    linked: Option<ThreadLinkedPullRequest>,
    visible_count: usize,
    target: Option<String>,
}

impl PullRequests {
    fn new(row: &OrchestrationV2ThreadShell, linked: Option<ThreadLinkedPullRequest>) -> Self {
        let mut visible = row
            .pull_requests
            .as_ref()
            .and_then(Option::as_ref)
            .into_iter()
            .flatten()
            .filter(|link| link.source != ThreadPullRequestLinkSource::StackDismissed)
            .map(|link| {
                let key = normalize_key(link);
                (key.host.0, key.repository.0, key.number)
            })
            .collect::<Vec<_>>();
        visible.sort_unstable();
        let target = if visible.is_empty() {
            linked.as_ref().and_then(|pr| {
                serde_json::to_string(&(&pr.project_id, &pr.repository, pr.number)).ok()
            })
        } else {
            serde_json::to_string(&visible).ok()
        };
        Self {
            linked,
            visible_count: visible.len(),
            target,
        }
    }

    fn surface(&self, supports_detail: bool) -> Option<Surface> {
        if self.visible_count > 0
            && (self.visible_count > 1 || self.linked.is_none() || !supports_detail)
        {
            Surface::singleton("pull-requests")
        } else {
            self.linked
                .as_ref()
                .filter(|_| supports_detail)
                .map(pull_request_surface)
        }
    }
}

fn pull_request_surface(pr: &ThreadLinkedPullRequest) -> Surface {
    let key = legacy_key(pr);
    let mut surface = Surface::pull_request(
        None,
        &pr.project_id.0,
        Some(&key.host.0),
        &key.repository.0,
        pr.number,
    );
    if let SurfaceContent::PullRequest { url, .. } = &mut surface.content {
        *url = Some(pr.url.0.clone());
    }
    surface
}

fn follows_selected(
    previous: Option<&ThreadLinkedPullRequest>,
    linked: Option<&ThreadLinkedPullRequest>,
    panel: Option<&Panel>,
) -> bool {
    let active = panel.and_then(Panel::active).and_then(|surface| {
        let SurfaceContent::PullRequest {
            project_id,
            repository,
            number,
            ..
        } = &surface.content
        else {
            return None;
        };
        Some(RightPanelSurface::PullRequest {
            project_id: t3_client::types::ProjectId(project_id.clone()),
            repository: repository.clone(),
            number: *number,
        })
    });
    should_retarget_thread_pull_request_panel(previous, linked, active.as_ref())
}

#[derive(Clone, PartialEq)]
struct CompletedDiff {
    status: &'static str,
    loaded_files: usize,
    total_files: usize,
    additions: u64,
    deletions: u64,
}

#[derive(Clone, Default, PartialEq)]
struct Turn {
    running: Option<RunId>,
    completed: Option<RunId>,
    checkpoint: Option<CompletedDiff>,
}

fn run_id(id: IdOrIndex<RunId>) -> Option<RunId> {
    match id {
        IdOrIndex::Id(id) => Some(id),
        IdOrIndex::Index(_) => None,
    }
}

pub(super) fn observe(host: PanelHost, key: ThreadKey, embedded: bool) {
    let Some(inputs) = use_context::<Inputs>() else {
        return;
    };
    // Embedded chat has no right-panel host of its own.
    if embedded {
        return;
    }
    let owner = TaskOwner::here();
    let diff = use_context::<super::diff::DiffPanelRuntime>();
    let store = crate::runtime::rt().store;
    let shell = store.shell(key.environment.clone());
    let config = store.environment_config(key.environment.clone());
    let detail = store.thread(key.clone());
    let panel = host.panel(key.clone());
    let plan_sheet = computed(move || {
        let maximized = panel.with(|panel| panel.maximized == Some(true));
        PanelLayout::of(window().width.0, maximized) == PanelLayout::Sheet
    });
    let preferences = inputs.enabled;
    let repository = signal(None);
    let watching_repository = signal(false);
    let watch_key = key.clone();
    effect(move || {
        if preferences.get() == Some(true) && !watching_repository.get_untracked() {
            watching_repository.set(true);
            let mut status = (inputs.repository)(watch_key.clone());
            owner.spawn(async move {
                while let Some(value) = status.next().await {
                    repository.set(value);
                }
            });
        }
    });
    let scope = key.clone();
    let requests = computed(move || {
        shell.with(|shell| {
            let row = shell
                .as_ref()?
                .threads
                .iter()
                .find(|row| row.id == scope.thread)?;
            let linked = row.linked_pull_request.clone().flatten().or_else(|| {
                detail.with(|detail| {
                    detail
                        .as_ref()?
                        .thread
                        .linked_pull_request
                        .clone()
                        .flatten()
                })
            });
            Some(PullRequests::new(row, linked))
        })
    });
    let turn = store.thread_state(key.clone(), |state| {
        let projection = state?.projection.as_deref()?;
        let millis = |date: &t3_contracts::wire::WireDateTime| {
            t3_client::time::epoch_ms(&date.0).unwrap_or_default()
        };
        let running = derive_thread_structure_runtime(projection, &millis)
            .and_then(|runtime| runtime.active_run_id)
            .and_then(run_id);
        let completed = derive_latest_thread_run(projection, &millis)
            .filter(|latest| latest.status == OrchestrationV2RunStatus::Completed)
            .and_then(|latest| run_id(latest.run_id));
        let checkpoint = completed.as_ref().and_then(|run| {
            let checkpoint = projection.checkpoints.iter().find(|checkpoint| {
                checkpoint.app_run_ordinal.is_some()
                    && matches!(&checkpoint.run_id, Some(IdOrIndex::Id(id)) if id == run)
            })?;
            let totals = checkpoint_file_totals(checkpoint);
            Some(CompletedDiff {
                status: match checkpoint.status {
                    CheckpointStatus::Ready => "ready",
                    CheckpointStatus::Missing => "missing",
                    CheckpointStatus::Error => "error",
                    CheckpointStatus::Stale => "stale",
                },
                loaded_files: checkpoint.files.len(),
                total_files: usize::try_from(totals.count).unwrap_or(usize::MAX),
                additions: totals.additions,
                deletions: totals.deletions,
            })
        });
        Some(Turn {
            running,
            completed,
            checkpoint,
        })
    });
    let capability = computed(move || {
        config.with(|config| {
            config
                .as_ref()
                .map(|config| supports_pull_request_detail(&config.environment.capabilities))
        })
    });
    let previous_choices = stored(None::<ProactivePanelObservation>);
    let observed_links = global::<ObservedPullRequests>();
    let thread_key = legacy_thread_key(&key);
    effect(move || {
        let Some(requests) = requests.get() else {
            return;
        };
        let turn = turn.get();
        let preferences = preferences.get();
        let sheet = plan_sheet.get();
        let capability = capability.get();
        let previous_link = observed_links.with_untracked(|links| links.0.get(&key).cloned());
        let (revision, follow_selected) = host.read_store(|store| {
            (
                store.user_revision(&key),
                follows_selected(
                    previous_link.as_ref(),
                    requests.linked.as_ref(),
                    store.by_thread.get(&key),
                ),
            )
        });
        let running = turn.as_ref().and_then(|turn| turn.running.as_ref());
        let mut choices = previous_choices.with(|previous| {
            observe_proactive_panel_user_choice(
                previous.as_ref(),
                thread_key.clone(),
                running.cloned(),
                revision,
            )
        });
        let expected = choices.user_action_revision;
        if follow_selected && let Some(linked) = &requests.linked {
            host.open_proactive(&key, pull_request_surface(linked), None, expected, true);
        }

        // A missing link while details load leaves the last observed link intact.
        if requests.linked.is_some() || turn.is_some() {
            observed_links.update(|links| {
                if let Some(linked) = &requests.linked {
                    links.0.insert(key.clone(), linked.clone());
                } else {
                    links.0.remove(&key);
                }
            });
        }
        let enabled = should_open_proactively(
            preferences == Some(true),
            preferences.is_some(),
            embedded,
            sheet,
            expected,
            revision,
        );
        let mut selected_diff = false;
        if preferences.is_some() {
            let new_link = preferences == Some(true)
                && !sheet
                && should_open_proactive_pull_request(
                    choices.target_key.as_ref().and_then(|key| key.as_deref()),
                    requests.target.as_deref(),
                );
            let defer_link = new_link && capability.is_none();
            if !defer_link {
                choices.target_key = Some(requests.target.clone());
            }
            if enabled
                && new_link
                && !follow_selected
                && let Some(supports_detail) = capability
                && let Some(surface) = requests.surface(supports_detail)
            {
                host.open_proactive(&key, surface, None, expected, false);
            }
            if let Some(turn) = &turn {
                let completed = turn.completed.as_ref();
                let pr_takes_precedence = requests.target.is_some()
                    && (capability != Some(false) || requests.visible_count > 0);
                let diff_action = if preferences == Some(true)
                    && !sheet
                    && !pr_takes_precedence
                    && should_open_proactive_turn_diff(
                        choices.running_turn_id.as_ref().map(|run| run.as_ref()),
                        running,
                        completed,
                        completed.is_some(),
                    ) {
                    resolve_proactive_turn_diff_action(
                        turn.checkpoint.as_ref().map(|checkpoint| CheckpointDiff {
                            status: checkpoint.status,
                            loaded_file_count: checkpoint.loaded_files,
                            total_file_count: checkpoint.total_files,
                            additions: checkpoint.additions,
                            deletions: checkpoint.deletions,
                        }),
                        repository.get(),
                    )
                } else {
                    ProactiveTurnDiffAction::Ignore
                };
                if diff_action != ProactiveTurnDiffAction::Defer && !defer_link {
                    choices.running_turn_id = Some(running.cloned());
                }
                if diff_action == ProactiveTurnDiffAction::Open
                    && let Some(run) = completed
                    && let Some(surface) = Surface::singleton("diff")
                {
                    // The store records a completed offer even when a later manual action wins.
                    selected_diff =
                        host.open_proactive(&key, surface, Some(&run.0), expected, false);
                }
            }
        }
        previous_choices.replace(Some(choices));
        if selected_diff && let Some(diff) = &diff {
            super::diff::run(owner, diff.0.select_scope(&key, "branch"));
        }
    });
}

pub(super) fn pull_requests_registration(
    key: ThreadKey,
    host: PanelHost,
) -> Option<PanelRegistration> {
    let inputs = use_context::<Inputs>()?;
    let store = crate::runtime::rt().store;
    let config = store.environment_config(key.environment.clone());
    let shell = store.shell(key.environment);
    let available = move || {
        config.with(Option::is_some)
            && shell.with(|shell| {
                shell
                    .as_ref()
                    .and_then(|shell| shell.threads.iter().find(|row| row.id == key.thread))
                    .and_then(|row| row.pull_requests.as_ref()?.as_ref())
                    .is_some_and(|links| {
                        links
                            .iter()
                            .any(|link| link.source != ThreadPullRequestLinkSource::StackDismissed)
                    })
            })
    };
    let available = computed(available);
    Some(PanelRegistration::new(
        SurfaceKind::PullRequests,
        Prop::bind(move || {
            (!available.get()).then(|| {
                crate::i18n::Text::from("No linked pull requests are available for this thread.")
            })
        }),
        move |key| {
            if available.get_untracked()
                && let Some(surface) = Surface::singleton("pull-requests")
            {
                host.apply(&key, super::Action::OpenSurface(surface));
            }
        },
        move |context| (inputs.pull_requests)(context.thread),
    ))
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tests;
