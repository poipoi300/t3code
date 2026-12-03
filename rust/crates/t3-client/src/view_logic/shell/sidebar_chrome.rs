//! Presentation and drop routing shared by the sidebar's host adapters.

use std::collections::BTreeSet;

use serde_json::Value;
use t3_contracts::environment::EnvironmentMachineKind;

use crate::{
    platform::HostResource,
    thread_views::{composer::citations, drafts::web_has_user_content},
    types::{EnvironmentId, ProjectId},
    view_logic::context_references::collect_references,
    workspace::{ProjectKey, projects::ProjectGroup},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectEnvironmentBadge {
    pub labels: String,
    pub also_here: bool,
    pub machine: EnvironmentMachineKind,
}

pub fn project_environment_badge(
    group: &ProjectGroup,
    primary: Option<&EnvironmentId>,
    label: impl Fn(&EnvironmentId) -> Option<String>,
    machine: impl Fn(&EnvironmentId) -> EnvironmentMachineKind,
) -> Option<ProjectEnvironmentBadge> {
    let mut remote: Vec<_> = group
        .members
        .iter()
        .map(|member| &member.environment)
        .filter(|id| Some(*id) != primary)
        .map(|id| (label(id).unwrap_or_else(|| "Remote".into()), id))
        .collect();
    remote.sort_by(|(left, left_id), (right, right_id)| {
        left.to_lowercase()
            .cmp(&right.to_lowercase())
            .then_with(|| left.cmp(right))
            .then_with(|| left_id.cmp(right_id))
    });
    let (_, first) = remote.first()?;
    let machine = machine(first);
    let also_here = remote.len() < group.members.len();
    remote.dedup_by(|(left, _), (right, _)| left == right);
    Some(ProjectEnvironmentBadge {
        labels: remote
            .into_iter()
            .map(|(label, _)| label)
            .collect::<Vec<_>>()
            .join(", "),
        also_here,
        machine,
    })
}

pub fn machine_label(kind: EnvironmentMachineKind) -> &'static str {
    match kind {
        EnvironmentMachineKind::Server => "Server",
        EnvironmentMachineKind::Cloud => "Cloud VM",
        EnvironmentMachineKind::Linux => "Linux/WSL",
        EnvironmentMachineKind::Desktop => "Desktop",
        EnvironmentMachineKind::Laptop => "Laptop",
        EnvironmentMachineKind::MacMini => "Mini PC",
        EnvironmentMachineKind::MacStudio => "Workstation",
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DraftPreview {
    Prompt(String),
    Attachments(usize),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SidebarDraft {
    pub id: String,
    pub project: ProjectKey,
    pub preview: DraftPreview,
    pub created_at: String,
}

fn draft_preview(draft: &Value) -> DraftPreview {
    let prompt = draft["prompt"].as_str().unwrap_or_default();
    let mut preview = String::new();
    let mut end = 0;
    for reference in collect_references(prompt) {
        preview.push_str(&prompt[end..reference.start]);
        preview.push_str(reference.label);
        end = reference.end;
    }
    preview.push_str(&prompt[end..]);
    for matched in citations::collect(&preview) {
        preview = preview.replacen(&matched.source, &matched.citation.text, 1);
    }
    let first_line = t3_contracts::wire::trim_js(&preview)
        .split('\n')
        .next()
        .unwrap_or_default();
    if !first_line.is_empty() {
        return DraftPreview::Prompt(first_line.into());
    }
    let count = |field| draft[field].as_array().map_or(0, Vec::len);
    DraftPreview::Attachments(
        count("images").max(count("persistedAttachments"))
            + count("files")
            + count("terminalContexts")
            + count("previewAnnotations")
            + count("reviewComments"),
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SidebarDrafts {
    pub rows: Vec<SidebarDraft>,
    sessions: BTreeSet<String>,
}

pub fn sidebar_drafts(document: &Value) -> SidebarDrafts {
    let mut sessions = BTreeSet::new();
    let mut rows = document["draftThreadsByThreadKey"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(id, session)| {
            let draft = &document["draftsByThreadKey"][id];
            session["promotedTo"].is_null().then_some(())?;
            sessions.insert(id.clone());
            web_has_user_content(draft).then_some(())?;
            Some(SidebarDraft {
                id: id.clone(),
                project: ProjectKey {
                    environment: EnvironmentId(session["environmentId"].as_str()?.into()),
                    project: ProjectId(session["projectId"].as_str()?.into()),
                },
                preview: draft_preview(draft),
                created_at: session["createdAt"].as_str()?.into(),
            })
        })
        .collect::<Vec<_>>();
    rows.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    SidebarDrafts { rows, sessions }
}

/// Keeps the active row's preview fixed until navigation releases it.
#[derive(Default)]
pub struct DraftBlock {
    active: Option<String>,
    frozen: Option<SidebarDraft>,
}

impl DraftBlock {
    pub fn rows(
        &mut self,
        live: &SidebarDrafts,
        active: Option<String>,
        scope: Option<&BTreeSet<ProjectKey>>,
    ) -> Vec<SidebarDraft> {
        if self.active != active {
            self.frozen = live
                .rows
                .iter()
                .find(|draft| Some(&draft.id) == active.as_ref())
                .cloned();
            self.active = active;
        }
        let mut rows = live
            .rows
            .iter()
            .filter(|draft| Some(&draft.id) != self.active.as_ref())
            .chain(
                self.frozen
                    .iter()
                    .filter(|draft| live.sessions.contains(&draft.id)),
            )
            .filter(|draft| scope.is_none_or(|scope| scope.contains(&draft.project)))
            .cloned()
            .collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            right
                .created_at
                .cmp(&left.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        rows
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DroppedFolder {
    pub path: Option<String>,
    pub name: String,
}

#[derive(Default)]
pub struct SidebarDrop {
    pub folders: Vec<DroppedFolder>,
    pub files: Vec<HostResource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropNotice {
    DesktopOnly,
    LocalDisconnected,
    FilesNeedThread,
}

impl DropNotice {
    pub fn copy(self) -> (&'static str, &'static str) {
        match self {
            Self::DesktopOnly => (
                "Dropping folders needs the desktop app",
                "Browsers do not share folder paths. Use Add project to choose a folder.",
            ),
            Self::LocalDisconnected => (
                "This computer's server is not connected yet",
                "Try again when it connects.",
            ),
            Self::FilesNeedThread => (
                "Only folders can be added as projects",
                "Drop files on a thread to attach them.",
            ),
        }
    }
}

pub fn folder_drop_notice(desktop: bool, ready: bool) -> Option<DropNotice> {
    if !desktop {
        Some(DropNotice::DesktopOnly)
    } else if !ready {
        Some(DropNotice::LocalDisconnected)
    } else {
        None
    }
}

#[cfg(test)]
#[path = "sidebar_chrome_tests.rs"]
mod tests;
