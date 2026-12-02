use nsh_core::prelude::*;
use t3_client::{
    services::resources::Resource,
    thread_views::threads::search::{ThreadSearchScope, thread_search_input},
    types::{EnvironmentId, Generation, ProjectId, ThreadKey},
    view_logic::shell::sidebar::is_hidden_thread,
};
use t3_contracts::{
    orchestration_v2::{
        OrchestrationV2SearchThreadsInput, OrchestrationV2SearchThreadsResult,
        OrchestrationV2ThreadShell,
    },
    wire::trim_js,
};

use super::{EditorActions, fold_query};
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

    let response = signal(None::<(Search, Rc<OrchestrationV2SearchThreadsResult>)>);
    let lease = region(
        move || {
            request.get().filter(|request| {
                settled.with(|settled| settled.as_ref() == Some(&request.input.query.0))
            })
        },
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
                effect(move || {
                    if let Some(data) = query.get().value
                        && data
                            .snapshot_sequence
                            .is_some_and(|sequence| sequence >= search.cut)
                    {
                        response.set(Some((search.clone(), data)));
                    }
                });
                view()
            })
        },
    );
    let older = computed(move || {
        let Some(request) = request.get() else {
            return Vec::new();
        };
        let Some((search, data)) = response.get() else {
            return Vec::new();
        };
        let previous_query = fold_query(&search.input.query.0);
        let current_query = fold_query(&request.input.query.0);
        if search.environment != request.environment
            || search.session != request.session
            || search.shell_generation != request.shell_generation
            || search.cut != request.cut
            || search.input.project_ids != request.input.project_ids
            || search.input.older_settled_before != request.input.older_settled_before
            || previous_query.is_empty()
            || current_query.is_empty()
            || !(current_query.starts_with(&previous_query)
                || previous_query.starts_with(&current_query))
        {
            return Vec::new();
        }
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

pub(super) fn selected_title(
    actions: EditorActions,
    target: Memo<Option<ThreadKey>>,
) -> (AnyElement, Memo<Option<String>>) {
    let response = signal(None::<(ThreadKey, Generation, String)>);
    let request = computed(move || {
        actions.context.revision();
        let key = target.get()?;
        let session = actions
            .service
            .with(|service| service.0.automation_session(&key.environment))?;
        Some((key, session))
    });
    let lease = region(
        move || request.get(),
        move |target| {
            target.map(|(key, session)| {
                let lease = actions.service.with(|service| service.0.thread_title(&key));
                let result = super::observe(
                    actions.context,
                    actions.service,
                    &key.environment,
                    lease,
                    Resource::settled_snapshot_for_session,
                );
                effect(move || {
                    let title = result.get().value.and_then(|titles| {
                        let title = trim_js(titles.get(&key.thread)?);
                        (!title.is_empty()).then(|| (key.clone(), session, title.to_owned()))
                    });
                    response.set(title);
                });
                view()
            })
        },
    );
    let title = computed(move || {
        let (target, generation) = request.get()?;
        let (key, session, title) = response.get()?;
        (target == key && generation == session).then_some(title)
    });
    (lease, title)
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
