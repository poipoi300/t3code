use nsh_core::prelude::*;
use t3_client::{
    services::resources::Resource,
    thread_views::threads::search::{ThreadSearchScope, thread_search_input},
    types::{EnvironmentId, Generation, ProjectId, QueryState},
    view_logic::shell::sidebar::is_hidden_thread,
};
use t3_contracts::{
    orchestration_v2::{
        OrchestrationV2SearchThreadsInput, OrchestrationV2SearchThreadsResult,
        OrchestrationV2ThreadShell,
    },
    wire::trim_js,
};

use super::EditorActions;
use crate::screens::settings::shell::region;
use std::{rc::Rc, time::Duration};

const SEARCH_DEBOUNCE_MS: u64 = 120;
const MAX_QUERY_UNITS: usize = 200;

#[derive(Clone, PartialEq)]
struct Search {
    environment: EnvironmentId,
    session: Generation,
    shell_generation: u64,
    cut: u64,
    input: OrchestrationV2SearchThreadsInput,
}

pub(super) fn search(
    actions: EditorActions,
    project: Memo<Option<ProjectId>>,
    shown: Memo<bool>,
    query: Signal<String>,
) -> (AnyElement, Memo<Vec<OrchestrationV2ThreadShell>>) {
    let store = stored(actions.service.with(|service| service.0.store()));
    let normalized = computed(move || normalized_query(&query.get()));
    let settled = signal(None::<String>);
    let debounce = region(
        move || normalized.get(),
        move |query| {
            if let Some(query) = query {
                set_timeout(Duration::from_millis(SEARCH_DEBOUNCE_MS), move || {
                    settled.set(Some(query));
                });
            } else {
                settled.set(None);
            }
            view()
        },
    );
    let request = computed(move || {
        if !shown.get() {
            return None;
        }
        let query = normalized.get()?;
        if !settled.with(|settled| settled.as_ref() == Some(&query)) {
            return None;
        }
        actions.context.revision();
        let environment = actions.environment.get();
        let session = actions
            .service
            .with(|service| service.0.automation_session(&environment))?;
        let snapshot = store.with(|store| store.snapshot());
        let state = snapshot.environments.get(&environment)?;
        let older = state.shell.snapshot.as_ref()?.older_settled.as_ref()?;
        Some(Search {
            input: thread_search_input(
                &query,
                &ThreadSearchScope {
                    project_ids: Some(vec![project.get()?]),
                    titles_only: Some(true),
                    ..Default::default()
                },
                &environment,
                Some(older.before.clone()),
            )?,
            environment,
            session,
            shell_generation: state.shell.generation,
            cut: older.as_of_sequence,
        })
    });

    let response = signal(None::<(Search, QueryState<Rc<OrchestrationV2SearchThreadsResult>>)>);
    let lease = region(
        move || request.get(),
        move |search| {
            search.map(|search| {
                let lease = actions.service.with(|service| {
                    service.0.search_threads(
                        &search.environment,
                        search.input.clone(),
                        search.shell_generation,
                    )
                });
                let query = super::observe(
                    actions.context,
                    actions.service,
                    &search.environment,
                    lease,
                    Resource::settled_snapshot_for_session,
                );
                effect(move || response.set(Some((search.clone(), query.get()))));
                view()
            })
        },
    );
    let older = computed(move || {
        let Some(request) = request.get() else {
            return Vec::new();
        };
        let Some((search, state)) = response.get() else {
            return Vec::new();
        };
        let Some(data) = state.value.filter(|data| {
            search == request
                && data
                    .snapshot_sequence
                    .is_some_and(|sequence| sequence >= request.cut)
        }) else {
            return Vec::new();
        };
        actions.context.revision();
        let snapshot = store.with(|store| store.snapshot());
        let Some(state) = snapshot.environments.get(&search.environment) else {
            return Vec::new();
        };
        let Some(shell) = state.shell.snapshot.as_ref() else {
            return Vec::new();
        };
        data.threads
            .iter()
            .flatten()
            .filter(|thread| {
                thread.archived_at.is_none()
                    && !is_hidden_thread(&thread.lineage)
                    && !state.shell.removed_at.contains_key(&thread.id)
                    && !shell
                        .threads
                        .iter()
                        .chain(&shell.archived_threads)
                        .any(|row| row.id == thread.id)
            })
            .cloned()
            .collect()
    });
    (view().child(debounce).child(lease).into_element(), older)
}

fn normalized_query(query: &str) -> Option<String> {
    let query = trim_js(query);
    let mut units = 0;
    let end = query
        .char_indices()
        .find_map(|(index, character)| {
            units += character.len_utf16();
            (units > MAX_QUERY_UNITS).then_some(index)
        })
        .unwrap_or(query.len());
    let query = trim_js(&query[..end]);
    (query.encode_utf16().count() >= 2).then(|| query.to_owned())
}
