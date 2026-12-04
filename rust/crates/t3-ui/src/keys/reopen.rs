//! Port of ReopenClosedViewShortcut.tsx. Closed tabs keep their owning route.

use std::rc::Rc;

use futures::{StreamExt, channel::mpsc};
use nsh_core::prelude::*;
use t3_client::{
    composition::ClientRuntime,
    platform::{Platform, Storage, StorageArea, StorageKey, StorageWrite},
    store::StoreSnapshot,
    types::{ProjectId, SyncStatus, ThreadKey},
    view_logic::shell::{
        closed_views::{
            ClosedView, ClosedViews, Entry, OwnerState, STORAGE_KEY, panel_restore_actions,
            plan_next_reopen, pull_requests_search_for_restore,
        },
        panels::{Panel, SurfaceContent},
    },
    workspace::pr_views::preferences::ListSearch,
};

use crate::{
    i18n::Text,
    runtime::{Rt, tasks::watch},
    screens::{
        palette::palette_controller,
        panel::{Action, workspace_panel_history, workspace_panel_host},
    },
    state::{
        nav::{Navigator, Route},
        url::{AwaitedNavigationError, Location, UrlRequest, UrlState, path_for},
    },
    ui::toast::{ToastOptions, Variant, toast_manager},
};

use super::bindings::{Keybindings, Phase, Scope};

pub(super) fn install<P: Platform + Clone + 'static>(
    keys: Keybindings,
    nav: Navigator,
    runtime: Rt,
    client: Option<(ClientRuntime<P>, P)>,
) {
    let history = workspace_panel_history();
    let history_ready = signal(client.is_none());
    let client = client.map(|(client, platform)| {
        persist_history(platform, history, history_ready);
        client
    });
    let host = workspace_panel_host();
    let urls = use_context::<UrlState>();
    let palette = palette_controller();
    let (send, mut receive) = mpsc::unbounded();
    watch(async move {
        while receive.next().await.is_some() {
            let snapshot = runtime.store.store().snapshot();
            let catalogue = runtime.environments_signal().get_untracked();
            let catalog_ready = client
                .as_ref()
                .is_none_or(|client| client.first_run().catalog_ready());
            let mut stale = Vec::new();
            let restore = host.read_store(|panels| {
                let empty = Panel::default();
                history.with_untracked(|history| {
                    let plan = plan_next_reopen(&history.entries, |entry| {
                        let key = entry.view.key();
                        let owner = destination(&snapshot, &key, client.as_ref());
                        OwnerState {
                            environment_known: global_pull_requests(&key)
                                || catalogue.iter().any(|env| env.id == key.environment),
                            catalog_ready,
                            owner_exists: owner.is_some(),
                            side_chat_exists: side_chat_exists(entry, &snapshot, &key),
                            shell_live: global_pull_requests(&key)
                                || snapshot
                                    .environments
                                    .get(&key.environment)
                                    .is_some_and(|env| env.shell.status == SyncStatus::Live),
                            panel: panels.by_thread.get(&key).unwrap_or(&empty),
                        }
                    });
                    stale.extend(plan.drop.into_iter().map(|entry| entry.id.clone()));
                    plan.restore.cloned()
                })
            });
            if !stale.is_empty() {
                history.update(|history| {
                    for id in stale {
                        history.remove(&id);
                    }
                });
            }
            let Some(entry) = restore else { continue };
            let key = entry.view.key();
            let Some((route, project)) = destination(&snapshot, &key, client.as_ref()) else {
                continue;
            };
            let project_available = project.is_some_and(|project| {
                snapshot
                    .environments
                    .get(&key.environment)
                    .and_then(|env| env.shell.snapshot.as_ref())
                    .is_some_and(|shell| shell.projects.iter().any(|row| row.id == project))
            });
            let actions = match &entry.view {
                ClosedView::PanelTab { surface, .. } => host.read_store(|panels| {
                    let empty = Panel::default();
                    let panel = panels
                        .by_thread
                        .get(panels.host_ref(&key))
                        .unwrap_or(&empty);
                    panel_restore_actions(surface, panel, project_available)
                }),
                ClosedView::Browser { snapshot, .. } => {
                    if let Some(client) = &client {
                        client
                            .browser_preview(key.clone())
                            .reopen(snapshot)
                            .await
                            .ok()
                            .map(|browser| vec![Action::OpenBrowser(Some(browser.tab_id.0))])
                    } else {
                        None
                    }
                }
            };
            let Some(actions) = actions else {
                history.update(|history| history.defer(&entry.id));
                continue;
            };
            batch(|| {
                for action in actions {
                    host.apply(&key, action);
                }
                history.update(|history| history.remove(&entry.id));
            });
            let Some(urls) = urls else {
                nav.open(route);
                continue;
            };
            let location = urls.location.get_untracked();
            let href = if route == Route::PullRequests {
                host.read_store(|panels| {
                    let empty = Panel::default();
                    let panel = panels.by_thread.get(&key).unwrap_or(&empty);
                    pull_requests_href(&location, panel)
                })
            } else {
                let Some(href) = path_for(&route) else {
                    continue;
                };
                if let Route::Thread(key) = &route
                    && crate::screens::panel::diff::active_for_route(key, host)
                {
                    Location::parse(&href).thread_diff_href(true)
                } else {
                    href
                }
            };
            if href == location.href() {
                continue;
            }
            let request = UrlRequest::Push(href);
            if let Err(AwaitedNavigationError::Failed(error)) =
                urls.request_awaitable(request).await
            {
                toast_manager().add(ToastOptions {
                    variant: Variant::Error,
                    title: Text::client_key("Could not reopen view"),
                    description: Some(error),
                    ..Default::default()
                });
            }
        }
    });
    keys.register(
        Scope {
            phase: Phase::Capture,
            when: Rc::new(move |_| {
                history_ready.get()
                    && !palette.is_open()
                    && history.with(|history| !history.entries.is_empty())
            }),
            ..Default::default()
        }
        .command("view.reopenClosed", move |event| {
            event.claim();
            if !event.key.repeat {
                let _ = send.unbounded_send(());
            }
            true
        }),
    );
}

fn persist_history(
    platform: impl Storage + 'static,
    history: Signal<ClosedViews>,
    ready: Signal<bool>,
) {
    let (send, mut changes) = mpsc::channel(1);
    let send = stored(send);
    effect(move || {
        history.with(|_| ());
        let _ = send.with(|send| send.try_send(()));
    });
    watch(async move {
        let area = StorageArea::Ordinary;
        let key = StorageKey::new("preferences", None, STORAGE_KEY);
        let Ok(mut saved) = platform.get(area, key.clone()).await else {
            ready.set(true);
            return;
        };
        if let Some(older) = saved
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .and_then(|record| ClosedViews::decode(record).ok())
        {
            history.update(|history| history.restore_older(older));
        }
        ready.set(true);
        while changes.next().await.is_some() {
            let Ok(record) = history.with_untracked(ClosedViews::encode) else {
                continue;
            };
            let value = Some(record.into_bytes());
            if value == saved {
                continue;
            }
            if platform
                .write(
                    area,
                    vec![StorageWrite {
                        key: key.clone(),
                        value: value.clone(),
                    }],
                )
                .await
                .is_ok()
            {
                saved = value;
            }
        }
    });
}

fn global_pull_requests(key: &ThreadKey) -> bool {
    key.environment.0 == "pull-requests-panel" && key.thread.0 == "pull-requests-panel"
}

fn thread_project(snapshot: &StoreSnapshot, key: &ThreadKey) -> Option<ProjectId> {
    let shell = snapshot
        .environments
        .get(&key.environment)?
        .shell
        .snapshot
        .as_ref()?;
    shell
        .threads
        .iter()
        .chain(&shell.archived_threads)
        .find(|thread| thread.id == key.thread)
        .map(|thread| thread.project_id.clone())
}

fn destination<P: Platform + Clone + 'static>(
    snapshot: &StoreSnapshot,
    key: &ThreadKey,
    client: Option<&ClientRuntime<P>>,
) -> Option<(Route, Option<ProjectId>)> {
    if global_pull_requests(key) {
        return Some((Route::PullRequests, None));
    }
    if let Some(project) = thread_project(snapshot, key) {
        return Some((Route::Thread(key.clone()), Some(project)));
    }
    let (id, project) = client?.new_threads().draft_for_thread(key)?;
    Some((Route::Draft(id), Some(project)))
}

fn side_chat_exists(entry: &Entry, snapshot: &StoreSnapshot, key: &ThreadKey) -> bool {
    if let ClosedView::PanelTab { surface, .. } = &entry.view
        && let SurfaceContent::SideChat { thread_id } = &surface.content
    {
        return thread_project(
            snapshot,
            &ThreadKey {
                environment: key.environment.clone(),
                thread: thread_id.clone(),
            },
        )
        .is_some();
    }
    true
}

fn pull_requests_href(location: &Location, panel: &Panel) -> String {
    let mut search = if location.route == Route::PullRequests {
        ListSearch::parse(&location.search)
    } else {
        ListSearch::default()
    };
    let filter = |name| Some(search.value(name)).filter(|value| !value.is_empty());
    let fields = pull_requests_search_for_restore(
        serde_json::json!({
            "state": filter("state"),
            "involvement": filter("involvement"),
        }),
        panel.selected(),
    );
    search.set("selectedUrl", "");
    if let Some(fields) = fields.as_object() {
        for key in [
            "state",
            "involvement",
            "repository",
            "number",
            "selectedProjectId",
            "selectedHost",
            "selectedEnvironmentId",
        ] {
            let value = fields.get(key);
            let number = value
                .and_then(serde_json::Value::as_u64)
                .map(|number| number.to_string());
            search.set(
                key,
                number
                    .as_deref()
                    .or_else(|| value.and_then(serde_json::Value::as_str))
                    .unwrap_or_default(),
            );
        }
    }
    search.href()
}
