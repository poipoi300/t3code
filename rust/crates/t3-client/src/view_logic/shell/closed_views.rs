//! Closed-view history and reopen plans. Browser recreation is an injected async operation.
use super::panels::{Action, Panel, PanelStore, Surface, SurfaceContent};
use crate::types::ThreadKey;
use serde::{Deserialize, Serialize};
use t3_contracts::{environment::ScopedThreadRef, preview::PreviewSessionSnapshot};
pub const STORAGE_KEY: &str = "t3code:closed-views:v2";
const HISTORY_LIMIT: usize = 20;
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum ClosedView {
    PanelTab {
        thread_ref: ScopedThreadRef,
        surface: Surface,
    },
    Browser {
        thread_ref: ScopedThreadRef,
        snapshot: PreviewSessionSnapshot,
    },
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    #[serde(flatten)]
    pub view: ClosedView,
}
impl ClosedView {
    pub fn thread(&self) -> &ScopedThreadRef {
        match self {
            Self::PanelTab { thread_ref, .. } | Self::Browser { thread_ref, .. } => thread_ref,
        }
    }
    pub fn key(&self) -> ThreadKey {
        let t = self.thread();
        ThreadKey {
            environment: t.environment_id.clone(),
            thread: t.thread_id.clone(),
        }
    }
    fn persistent(&self) -> bool {
        !matches!(self,Self::Browser{snapshot,..}if snapshot.profile_id.as_ref().and_then(Option::as_ref).is_some_and(|p|p==t3_contracts::browser_profile::INCOGNITO_BROWSER_PROFILE_ID))
    }
    fn valid(&self) -> bool {
        match self {
            Self::Browser { .. } => true,
            Self::PanelTab { surface, .. } => match &surface.content {
                SurfaceContent::Terminal { .. } | SurfaceContent::Unknown { .. } => false,
                SurfaceContent::Diff
                | SurfaceContent::Files { .. }
                | SurfaceContent::PullRequests => surface.id == surface.kind(),
                SurfaceContent::SideChat { thread_id } => {
                    surface.id == format!("side-chat:{}", thread_id.0)
                }
                SurfaceContent::PullRequest { number, .. } => {
                    *number > 0 && *number <= 9_007_199_254_740_991
                }
                SurfaceContent::Device { target, .. } => target
                    .as_ref()
                    .is_none_or(|t| matches!(t.platform.as_str(), "ios" | "android")),
                _ => true,
            },
        }
    }
    fn same_target(&self, other: &Self) -> bool {
        if self.thread() != other.thread() {
            return false;
        }
        match (self, other) {
            (Self::PanelTab { surface: a, .. }, Self::PanelTab { surface: b, .. }) => a.id == b.id,
            (Self::Browser { snapshot: a, .. }, Self::Browser { snapshot: b, .. }) => {
                a.tab_id == b.tab_id
            }
            _ => false,
        }
    }
}
#[derive(Debug, Clone, Default)]
pub struct ClosedViews {
    pub entries: Vec<Entry>,
}
impl ClosedViews {
    pub fn remember(&mut self, id: String, view: ClosedView) {
        self.entries.retain(|e| !e.view.same_target(&view));
        self.entries.insert(0, Entry { id, view });
        self.entries.truncate(HISTORY_LIMIT);
    }
    pub fn defer(&mut self, id: &str) {
        if let Some(i) = self.entries.iter().position(|e| e.id == id) {
            let e = self.entries.remove(i);
            self.entries.push(e);
        }
    }
    pub fn remove(&mut self, id: &str) {
        self.entries.retain(|e| e.id != id);
    }
    /// Closes received during storage hydration stay ahead of the saved stack.
    pub fn restore_older(&mut self, mut older: Self) {
        for entry in self.entries.drain(..).rev() {
            older.remember(entry.id, entry.view);
        }
        older.entries.truncate(HISTORY_LIMIT);
        *self = older;
    }
    pub fn decode(raw: &str) -> Result<Self, serde_json::Error> {
        let v: serde_json::Value = serde_json::from_str(raw)?;
        let state = v.get("state").unwrap_or(&v);
        Ok(Self {
            entries: state["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|e| serde_json::from_value::<Entry>(e.clone()).ok())
                .filter(|e| e.view.valid() && e.view.persistent())
                .collect(),
        })
    }
    pub fn encode(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(
            &serde_json::json!({"version":2,"state":{"entries":self.entries.iter().filter(|e|e.view.persistent()).collect::<Vec<_>>()}}),
        )
    }
}
pub struct OwnerState<'a> {
    pub environment_known: bool,
    pub catalog_ready: bool,
    pub owner_exists: bool,
    pub side_chat_exists: bool,
    pub shell_live: bool,
    pub panel: &'a Panel,
}
pub struct ReopenPlan<'a> {
    pub drop: Vec<&'a Entry>,
    pub restore: Option<&'a Entry>,
}
pub fn plan_next_reopen<'a, 'b>(
    entries: &'a [Entry],
    owner: impl Fn(&Entry) -> OwnerState<'b>,
) -> ReopenPlan<'a> {
    let mut drop = vec![];
    for entry in entries {
        let owner = owner(entry);
        if !owner.environment_known {
            if !owner.catalog_ready {
                break;
            }
            drop.push(entry);
            continue;
        }
        if !owner.owner_exists || !owner.side_chat_exists {
            if owner.shell_live {
                continue;
            }
            break;
        }
        let open=match &entry.view{ClosedView::PanelTab{surface,..}=>owner.panel.is_open&&owner.panel.surfaces.iter().any(|s|s.id==surface.id),ClosedView::Browser{snapshot,..}=>owner.panel.surfaces.iter().any(|s|matches!(&s.content,SurfaceContent::Preview{resource_id:Some(id)}if id==&snapshot.tab_id.0))};
        if open {
            drop.push(entry);
            continue;
        }
        return ReopenPlan {
            drop,
            restore: Some(entry),
        };
    }
    ReopenPlan {
        drop,
        restore: None,
    }
}
/// The browser callback returns its new server-assigned tab id only after a successful open.
pub async fn reopen<E>(
    view: &ClosedView,
    panels: &mut PanelStore,
    workspace_available: bool,
    open_browser: impl AsyncFnOnce(&PreviewSessionSnapshot) -> Result<String, E>,
) -> Result<bool, E> {
    let key = view.key();
    let default = Panel::default();
    let panel = panels
        .by_thread
        .get(panels.host_ref(&key))
        .unwrap_or(&default);
    let actions = match view {
        ClosedView::Browser { snapshot, .. } => {
            vec![Action::OpenBrowser(Some(open_browser(snapshot).await?))]
        }
        ClosedView::PanelTab { surface, .. } => {
            let Some(actions) = panel_restore_actions(surface, panel, workspace_available) else {
                return Ok(false);
            };
            actions
        }
    };
    for action in actions {
        panels.apply(&key, action);
    }
    Ok(true)
}

/// Restores through the ordinary panel actions so the host observes and persists the changes.
pub fn panel_restore_actions(
    surface: &Surface,
    panel: &Panel,
    workspace_available: bool,
) -> Option<Vec<Action>> {
    use SurfaceContent::*;
    let actions = match &surface.content {
        Preview {
            resource_id: Some(_),
        } => return None,
        Preview { resource_id: None } => vec![Action::OpenBrowser(None)],
        File {
            attachment: Some(attachment),
            ..
        } => {
            vec![Action::OpenAttachment(attachment.clone())]
        }
        File {
            relative_path,
            reveal_line,
            folder_trail,
            ..
        } if workspace_available => {
            let mut actions = vec![Action::OpenFile {
                path: relative_path.clone(),
                line: reveal_line.map(|n| n as f64),
            }];
            if let Some(trail) = folder_trail {
                actions.push(Action::NavigateFolder {
                    surface: surface.id.clone(),
                    path: relative_path.clone(),
                    trail: trail.clone(),
                    keep_source: false,
                });
            }
            actions
        }
        Files { folder_trail } if workspace_available => {
            let mut actions = vec![Action::Open("files".into())];
            if !panel.surfaces.iter().any(|s| s.kind() == "files")
                && let Some(trail) = folder_trail
            {
                actions.push(Action::NavigateFolder {
                    surface: surface.id.clone(),
                    path: String::new(),
                    trail: trail.clone(),
                    keep_source: false,
                });
            }
            actions
        }
        File { .. } | Files { .. } => return None,
        Device {
            target: Some(target),
            title,
        } => {
            let mut actions = vec![Action::OpenDevice {
                target: target.clone(),
                automatic: false,
            }];
            if let Some(title) = title {
                actions.push(Action::RenameDevice {
                    surface: surface.id.clone(),
                    title: title.clone(),
                });
            }
            actions
        }
        _ => vec![Action::OpenSurface(surface.clone().without_reveal())],
    };
    Some(actions)
}

pub fn pull_requests_search_for_restore(
    mut previous: serde_json::Value,
    selected: Option<&Surface>,
) -> serde_json::Value {
    let Some(object) = previous.as_object_mut() else {
        return previous;
    };
    for key in [
        "repository",
        "number",
        "selectedProjectId",
        "selectedHost",
        "selectedEnvironmentId",
    ] {
        object.remove(key);
    }
    for (key, default) in [("involvement", "all"), ("state", "open")] {
        if object.get(key).is_none_or(serde_json::Value::is_null) {
            object.insert(key.into(), default.into());
        }
    }
    if let Some(Surface {
        content:
            SurfaceContent::PullRequest {
                environment_id,
                project_id,
                host,
                repository,
                number,
                ..
            },
        ..
    }) = selected
    {
        object.insert("repository".into(), repository.clone().into());
        object.insert("number".into(), (*number).into());
        object.insert("selectedProjectId".into(), project_id.clone().into());
        if let Some(host) = host {
            object.insert("selectedHost".into(), host.clone().into());
        }
        if let Some(environment) = environment_id {
            object.insert("selectedEnvironmentId".into(), environment.clone().into());
        }
    }
    previous
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_contracts::base_schemas::{EnvironmentId, ThreadId};

    #[test]
    fn persisted_entries_queue_behind_current_closes_in_the_same_capped_stack() {
        let thread_ref = ScopedThreadRef {
            environment_id: EnvironmentId("env".into()),
            thread_id: ThreadId("thread".into()),
        };
        let mut older = ClosedViews::default();
        for n in 0..20 {
            older.remember(
                n.to_string(),
                ClosedView::PanelTab {
                    thread_ref: thread_ref.clone(),
                    surface: Surface::file(&format!("{n}.txt"), None, 0),
                },
            );
        }
        let snapshot = serde_json::from_value::<PreviewSessionSnapshot>(serde_json::json!({
            "threadId": "thread", "tabId": "one", "navStatus": { "_tag": "Idle" },
            "canGoBack": false, "canGoForward": false, "updatedAt": "2026-12-03T00:00:00Z"
        }))
        .unwrap();
        let mut recent = ClosedViews::default();
        recent.remember(
            "browser".into(),
            ClosedView::Browser {
                thread_ref: thread_ref.clone(),
                snapshot,
            },
        );
        recent.remember(
            "panel".into(),
            ClosedView::PanelTab {
                thread_ref,
                surface: Surface::singleton("diff").unwrap(),
            },
        );
        recent.restore_older(older);
        assert_eq!(recent.entries.len(), 20);
        assert_eq!(recent.entries[0].id, "panel");
        assert_eq!(recent.entries[1].id, "browser");
        assert_eq!(recent.entries.last().unwrap().id, "2");
    }
    fn diff_tab(environment: &str) -> ClosedView {
        ClosedView::PanelTab {
            thread_ref: ScopedThreadRef {
                environment_id: EnvironmentId(environment.into()),
                thread_id: ThreadId("thread".into()),
            },
            surface: Surface::singleton("diff").unwrap(),
        }
    }

    #[test]
    fn remember_replaces_a_reclosed_tab_and_keeps_other_environments() {
        let mut history = ClosedViews::default();
        history.remember("original".into(), diff_tab("env"));
        history.remember("other".into(), diff_tab("other"));
        history.remember("reclosed".into(), diff_tab("env"));
        assert_eq!(
            history
                .entries
                .iter()
                .map(|entry| entry.id.as_str())
                .collect::<Vec<_>>(),
            ["reclosed", "other"]
        );
    }

    #[test]
    fn unavailable_owners_are_skipped_only_if_their_shell_is_live() {
        let mut history = ClosedViews::default();
        history.remember("older".into(), diff_tab("connected"));
        history.remember("newer".into(), diff_tab("unavailable"));
        let panel = Panel::default();

        for (shell_live, expected) in [(true, Some("older")), (false, None)] {
            let plan = plan_next_reopen(&history.entries, |entry| {
                let available = entry.id == "older";
                OwnerState {
                    environment_known: true,
                    catalog_ready: true,
                    owner_exists: available,
                    side_chat_exists: true,
                    shell_live: available || shell_live,
                    panel: &panel,
                }
            });
            assert_eq!(plan.restore.map(|entry| entry.id.as_str()), expected);
            assert!(plan.drop.is_empty(), "a missing owner remains in history");
        }
    }
}
