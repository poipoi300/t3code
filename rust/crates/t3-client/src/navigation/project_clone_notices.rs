//! Application-wide clone notification lifecycle.
use crate::workspace::ProjectKey;
use t3_contracts::project_clone::ProjectCloneSnapshot;

#[derive(Debug, PartialEq)]
pub enum Change {
    Upsert(ProjectKey, Box<ProjectCloneSnapshot>),
    Close(ProjectKey),
    KeepUntilExpiry(ProjectKey),
}

use crate::types::EnvironmentId;
use std::collections::{BTreeMap, BTreeSet};
use t3_contracts::project_clone::{ProjectClonePhase, ProjectCloneStage};

#[derive(Default)]
pub struct CloneNotices {
    tracked: BTreeMap<ProjectKey, Box<ProjectCloneSnapshot>>,
    silenced: BTreeSet<ProjectKey>,
}

impl CloneNotices {
    pub fn silence(&mut self, key: ProjectKey) {
        self.silenced.insert(key);
    }

    /// A missing stream frame is handled by the caller. Only an authoritative list
    /// can remove a project, so replaying the same frame after reconnect is inert.
    pub fn update(
        &mut self,
        environment: &EnvironmentId,
        clones: &[ProjectCloneSnapshot],
        viewing: Option<&ProjectKey>,
    ) -> Vec<Change> {
        use ProjectClonePhase::*;
        let mut changes = Vec::new();
        let mut seen = BTreeSet::new();
        for clone in clones {
            let key = ProjectKey {
                environment: environment.clone(),
                project: clone.project_id.clone(),
            };
            seen.insert(key.clone());
            let viewing_project = viewing == Some(&key);
            if viewing_project {
                self.silence(key.clone());
            }
            if viewing_project
                || (self.silenced.contains(&key) && matches!(clone.phase, Running | Done))
            {
                if self.tracked.remove(&key).is_some() {
                    changes.push(Change::Close(key));
                }
                continue;
            }
            if self
                .tracked
                .get(&key)
                .is_some_and(|previous| same_render(previous, clone))
            {
                continue;
            }
            let snapshot = Box::new(clone.clone());
            self.tracked.insert(key.clone(), snapshot.clone());
            changes.push(Change::Upsert(key, snapshot));
        }
        self.tracked.retain(|key, clone| {
            if &key.environment != environment || seen.contains(key) {
                return true;
            }
            changes.push(if clone.phase == Done {
                Change::KeepUntilExpiry(key.clone())
            } else {
                Change::Close(key.clone())
            });
            false
        });
        changes
    }

    pub fn remove_environment(&mut self, environment: &EnvironmentId) -> Vec<ProjectKey> {
        let mut keys = Vec::new();
        self.tracked.retain(|key, _| {
            if &key.environment == environment {
                keys.push(key.clone());
                return false;
            }
            true
        });
        keys
    }
}

fn same_render(a: &ProjectCloneSnapshot, b: &ProjectCloneSnapshot) -> bool {
    a.phase == b.phase
        && a.stage == b.stage
        && a.percent == b.percent
        && a.detail.as_deref().unwrap_or_default() == b.detail.as_deref().unwrap_or_default()
        && a.stalled.unwrap_or(false) == b.stalled.unwrap_or(false)
        && a.error.as_deref().unwrap_or_default() == b.error.as_deref().unwrap_or_default()
}

pub fn display_name(clone: &ProjectCloneSnapshot) -> &str {
    clone.repository.as_ref().map_or_else(
        || {
            clone
                .destination_path
                .0
                .rsplit(['/', '\\'])
                .find(|part| !part.is_empty())
                .unwrap_or(&clone.destination_path.0)
        },
        |repo| &repo.name_with_owner.0,
    )
}

pub fn stage_label(stage: &ProjectCloneStage) -> &'static str {
    match stage {
        ProjectCloneStage::Connecting => "Connecting",
        ProjectCloneStage::Counting => "Counting objects",
        ProjectCloneStage::Receiving => "Receiving objects",
        ProjectCloneStage::Resolving => "Resolving deltas",
        ProjectCloneStage::Checkout => "Checking out files",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::EnvironmentId;
    use t3_contracts::project_clone::{ProjectClonePhase, ProjectCloneStage};

    #[test]
    fn changed_percentage_updates_existing_notice() {
        let mut notices = CloneNotices::default();
        let environment = EnvironmentId("localhost".into());
        let mut snapshot = clone();
        assert_eq!(
            notices
                .update(&environment, &[snapshot.clone()], None)
                .len(),
            1
        );
        snapshot.percent = Some(51);
        assert!(matches!(
            notices.update(&environment, &[snapshot], None).as_slice(),
            [Change::Upsert(_, clone)] if clone.percent == Some(51)
        ));
    }

    fn clone() -> ProjectCloneSnapshot {
        ProjectCloneSnapshot {
            project_id: "project".into(),
            remote_url: "https://localhost/project.git".into(),
            destination_path: "/code/project".into(),
            repository: None,
            phase: ProjectClonePhase::Running,
            stage: ProjectCloneStage::Receiving,
            percent: Some(50),
            detail: Some("1 MiB/s".into()),
            stalled: None,
            error: None,
            started_at: t3_contracts::WireDateTime("2026-01-01T00:00:00.000Z".into()),
            ended_at: None,
            sequence: 1,
        }
    }

    fn key(environment: &EnvironmentId) -> ProjectKey {
        ProjectKey {
            environment: environment.clone(),
            project: "project".into(),
        }
    }

    #[test]
    fn reconnect_dedupes_rendered_progress_and_same_ids_on_two_machines_stay_separate() {
        let mut notices = CloneNotices::default();
        let local = EnvironmentId("local".into());
        let target = EnvironmentId("target".into());
        let snapshot = clone();
        assert_eq!(
            notices.update(&local, std::slice::from_ref(&snapshot), None),
            vec![Change::Upsert(key(&local), Box::new(snapshot.clone()))]
        );
        let mut replay = snapshot.clone();
        replay.sequence += 1;
        replay.stalled = Some(false);
        assert!(notices.update(&local, &[replay], None).is_empty());
        assert_eq!(
            notices.update(&target, std::slice::from_ref(&snapshot), None),
            vec![Change::Upsert(key(&target), Box::new(snapshot.clone()))]
        );
        let mut stalled = snapshot;
        stalled.stalled = Some(true);
        assert_eq!(
            notices.update(&local, std::slice::from_ref(&stalled), None),
            vec![Change::Upsert(key(&local), Box::new(stalled))]
        );
    }

    #[test]
    fn viewing_silences_progress_and_success_but_failure_returns_after_navigation() {
        let mut notices = CloneNotices::default();
        let environment = EnvironmentId("local".into());
        let project = key(&environment);
        let mut snapshot = clone();
        assert_eq!(
            notices
                .update(&environment, &[snapshot.clone()], None)
                .len(),
            1
        );
        assert_eq!(
            notices.update(&environment, &[snapshot.clone()], Some(&project)),
            vec![Change::Close(project.clone())]
        );
        assert!(
            notices
                .update(&environment, &[snapshot.clone()], None)
                .is_empty()
        );
        snapshot.phase = ProjectClonePhase::Done;
        assert!(
            notices
                .update(&environment, &[snapshot.clone()], None)
                .is_empty()
        );
        snapshot.phase = ProjectClonePhase::Failed;
        snapshot.error = Some("Fixture failure".into());
        assert!(
            notices
                .update(&environment, &[snapshot.clone()], Some(&project))
                .is_empty()
        );
        assert_eq!(
            notices.update(&environment, &[snapshot.clone()], None),
            vec![Change::Upsert(project.clone(), Box::new(snapshot.clone()))]
        );
        snapshot.phase = ProjectClonePhase::Cancelled;
        assert_eq!(
            notices.update(&environment, &[snapshot.clone()], None),
            vec![Change::Upsert(project.clone(), Box::new(snapshot))]
        );
        assert_eq!(
            notices.update(&environment, &[], None),
            vec![Change::Close(project)]
        );
    }

    #[test]
    fn disappearing_success_keeps_its_timeout_and_running_removal_closes() {
        let mut notices = CloneNotices::default();
        let environment = EnvironmentId("local".into());
        let project = key(&environment);
        let mut snapshot = clone();
        assert_eq!(
            notices
                .update(&environment, &[snapshot.clone()], None)
                .len(),
            1
        );
        assert_eq!(
            notices.update(&environment, &[], None),
            vec![Change::Close(project.clone())]
        );
        snapshot.phase = ProjectClonePhase::Done;
        assert_eq!(notices.update(&environment, &[snapshot], None).len(), 1);
        assert_eq!(
            notices.update(&environment, &[], None),
            vec![Change::KeepUntilExpiry(project)]
        );
    }
}
