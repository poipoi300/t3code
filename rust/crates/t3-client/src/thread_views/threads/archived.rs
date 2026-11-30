use crate::{
    ClientStore,
    services::settings::{hidden_thread_tags, service::SettingsScopeView},
    state::shell::ShellState,
    thread_views::tag_filter::{FilterEnvironment, FilterThread, hidden_keys},
    types::{EnvironmentId, QueryState, SyncStatus, ThreadKey},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
use t3_contracts::orchestration_v2::{
    OrchestrationV2ArchivedShellSnapshot, OrchestrationV2ShellSnapshot, OrchestrationV2ThreadShell,
};
pub fn make_archived_threads_environment_key(ids: &[EnvironmentId]) -> String {
    let mut ids = ids.to_vec();
    ids.sort();
    ids.iter()
        .map(|id| id.0.as_str())
        .collect::<Vec<_>>()
        .join("\u{1f}")
}
pub fn parse_archived_threads_environment_key(key: &str) -> Vec<EnvironmentId> {
    if key.is_empty() {
        vec![]
    } else {
        key.split('\u{1f}')
            .map(|id| EnvironmentId(id.into()))
            .collect()
    }
}
pub(crate) fn current_live_shell(state: &ShellState) -> Option<&OrchestrationV2ShellSnapshot> {
    state
        .snapshot
        .as_deref()
        .filter(|_| state.status == SyncStatus::Live)
}

pub struct ArchivedEnvironment<'a> {
    pub id: &'a EnvironmentId,
    pub query: &'a QueryState<Rc<OrchestrationV2ArchivedShellSnapshot>>,
    pub hidden_tags: Option<&'a [String]>,
}
pub struct ArchivedThreadSnapshots {
    pub snapshots: Vec<(EnvironmentId, Rc<OrchestrationV2ArchivedShellSnapshot>)>,
    pub error: Option<String>,
    pub is_loading: bool,
}
pub fn archived_thread_snapshots(
    environments: &[ArchivedEnvironment<'_>],
    already_hidden: &BTreeSet<ThreadKey>,
    live: &BTreeSet<ThreadKey>,
    hiding_anywhere: bool,
) -> ArchivedThreadSnapshots {
    let filters: Vec<_> = environments
        .iter()
        .map(|e| FilterEnvironment {
            environment: e.id,
            threads: archived_answer(e.query).map_or_else(Vec::new, |s| {
                s.threads.iter().map(FilterThread::from).collect()
            }),
            hidden_tags: e.hidden_tags,
        })
        .collect();
    let hidden = hidden_keys(&filters, already_hidden, live, hiding_anywhere);
    ArchivedThreadSnapshots {
        is_loading: environments.iter().any(|e| e.query.loading),
        error: environments
            .iter()
            .any(|e| e.query.error.is_some())
            .then(|| "Failed to load archived threads.".into()),
        snapshots: environments
            .iter()
            .filter_map(|e| {
                let snapshot = archived_answer(e.query)?;
                if !snapshot.threads.iter().any(|t| {
                    hidden.contains(&ThreadKey {
                        environment: e.id.clone(),
                        thread: t.id.clone(),
                    })
                }) {
                    return Some((e.id.clone(), snapshot.clone()));
                }
                let mut filtered = (**snapshot).clone();
                filtered.threads.retain(|t| {
                    !hidden.contains(&ThreadKey {
                        environment: e.id.clone(),
                        thread: t.id.clone(),
                    })
                });
                Some((e.id.clone(), Rc::new(filtered)))
            })
            .collect(),
    }
}

fn archived_answer<T>(query: &QueryState<Rc<T>>) -> Option<&Rc<T>> {
    if query.loading || query.error.is_some() {
        return None;
    }
    query.value.as_ref()
}

#[derive(Clone, PartialEq)]
pub struct ArchivedGroup {
    pub title: String,
    pub threads: Vec<(EnvironmentId, OrchestrationV2ThreadShell)>,
}

#[derive(Clone, PartialEq)]
pub struct ArchivedSettings {
    pub groups: Vec<ArchivedGroup>,
    pub loading: bool,
    pub error: Option<String>,
    pub multiple_environments: bool,
}

pub fn archived_groups(
    view: &SettingsScopeView,
    queries: &[(
        EnvironmentId,
        QueryState<Rc<OrchestrationV2ArchivedShellSnapshot>>,
    )],
    store: &ClientStore,
) -> ArchivedSettings {
    let snapshot = store.snapshot();
    let tags: BTreeMap<_, _> = view
        .all_environments
        .iter()
        .filter_map(|environment| {
            Some((
                environment.environment_id.clone(),
                hidden_thread_tags(&environment.config.as_ref()?.settings)?,
            ))
        })
        .collect();
    let (live, hidden) = if tags.is_empty() {
        (BTreeSet::new(), BTreeSet::new())
    } else {
        let live_environments: Vec<_> = snapshot
            .environments
            .iter()
            .map(|(id, state)| {
                let threads = current_live_shell(&state.shell).map_or_else(Vec::new, |shell| {
                    shell.threads.iter().map(FilterThread::from).collect()
                });
                FilterEnvironment {
                    environment: id,
                    threads,
                    hidden_tags: tags.get(id).map(Vec::as_slice),
                }
            })
            .collect();
        let live = live_environments
            .iter()
            .flat_map(|environment| {
                environment.threads.iter().map(|row| ThreadKey {
                    environment: environment.environment.clone(),
                    thread: row.id.clone(),
                })
            })
            .collect::<BTreeSet<_>>();
        let hidden = hidden_keys(&live_environments, &BTreeSet::new(), &BTreeSet::new(), true);
        (live, hidden)
    };
    let queries: Vec<_> = queries
        .iter()
        .map(|(id, query)| ArchivedEnvironment {
            id,
            query,
            hidden_tags: tags.get(id).map(Vec::as_slice),
        })
        .collect();
    let archived = archived_thread_snapshots(&queries, &hidden, &live, !tags.is_empty());
    let mut rows_by_project = BTreeMap::<_, Vec<_>>::new();
    let mut waiting_for_shell = false;
    for (environment, shell) in &archived.snapshots {
        if shell.threads.is_empty() {
            continue;
        }
        let Some(live) = snapshot
            .environments
            .get(environment)
            .and_then(|state| current_live_shell(&state.shell))
        else {
            waiting_for_shell = true;
            continue;
        };
        let active: BTreeSet<_> = if live.snapshot_sequence >= shell.snapshot_sequence {
            live.threads.iter().map(|row| &row.id).collect()
        } else {
            BTreeSet::new()
        };
        for row in &shell.threads {
            if row.deleted_at.is_none()
                && !active.contains(&row.id)
                && view.scope.contains_project(environment, &row.project_id)
            {
                rows_by_project
                    .entry((environment, &row.project_id))
                    .or_default()
                    .push(row);
            }
        }
    }
    let multiple_machines = archived
        .snapshots
        .iter()
        .filter(|(environment, shell)| {
            shell
                .projects
                .iter()
                .any(|project| rows_by_project.contains_key(&(environment, &project.id)))
        })
        .count()
        > 1;
    let mut groups = Vec::<ArchivedGroup>::new();
    let mut group_indices = BTreeMap::new();
    for (environment, shell) in &archived.snapshots {
        for project in &shell.projects {
            let Some(rows) = rows_by_project.remove(&(environment, &project.id)) else {
                continue;
            };
            let logical = multiple_machines
                .then(|| {
                    view.groups.iter().find(|group| {
                        group.members.iter().any(|member| {
                            member.environment_id == *environment && member.id == project.id
                        })
                    })
                })
                .flatten();
            let index = if let Some(logical) = logical {
                *group_indices
                    .entry(&logical.project_key)
                    .or_insert_with(|| {
                        let index = groups.len();
                        groups.push(ArchivedGroup {
                            title: logical.display_name.clone(),
                            threads: Vec::new(),
                        });
                        index
                    })
            } else {
                let index = groups.len();
                groups.push(ArchivedGroup {
                    title: project.title.0.clone(),
                    threads: Vec::new(),
                });
                index
            };
            groups[index].threads.extend(
                rows.into_iter()
                    .map(|row| (environment.clone(), row.clone())),
            );
        }
    }
    for group in &mut groups {
        group
            .threads
            .sort_by(|(left_environment, left), (right_environment, right)| {
                let left_date = left.archived_at.as_ref().unwrap_or(&left.created_at);
                let right_date = right.archived_at.as_ref().unwrap_or(&right.created_at);
                right_date
                    .0
                    .cmp(&left_date.0)
                    .then_with(|| right.id.cmp(&left.id))
                    .then_with(|| left_environment.cmp(right_environment))
            });
    }
    ArchivedSettings {
        groups,
        loading: archived.is_loading || waiting_for_shell,
        error: archived.error,
        multiple_environments: multiple_machines,
    }
}
