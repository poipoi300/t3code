use super::*;
use crate::{
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    view_logic::chat_view::worktree_setup_agent_started,
};
use t3_contracts::{
    base_schemas::MessageId,
    rpc::{WsSubscribeWorktreeSetupRpc, WsWorktreeSetupCancelRpc},
    worktree_setup::{
        WorktreeSetupCancelInput, WorktreeSetupPhase, WorktreeSetupSnapshot,
        WorktreeSetupSubscribeInput,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DraftSetupAction {
    Cancel,
    WorkLocally,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DraftSetupView {
    pub snapshot: Rc<WorktreeSetupSnapshot>,
    pub can_cancel: bool,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct DraftTarget {
    pub id: String,
    pub key: ThreadKey,
    pub project: ProjectKey,
}

pub(super) const DRAFT_SUBMISSION: &str = "rustWorktreeDraftSubmission";

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct DraftSubmission {
    pub key: ThreadKey,
    pub project: crate::types::ProjectId,
    pub message: MessageId,
    pub settled: bool,
}

impl DraftSubmission {
    pub fn read(session: &Value, target: &DraftTarget) -> Option<Self> {
        let saved: Self = serde_json::from_value(session[DRAFT_SUBMISSION].clone()).ok()?;
        (saved.key == target.key && saved.project == target.project.project).then_some(saved)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cancellation {
    Idle,
    Pending,
    Cancelled(DraftSetupAction),
    Unknown,
}

pub(super) struct DraftSetup {
    pub target: DraftTarget,
    pub binding: SessionBoundAction<DraftTarget>,
    pub selected: Rc<dyn Fn() -> bool>,
    pub snapshot: RefCell<Option<Rc<WorktreeSetupSnapshot>>>,
    pub cancellation: Cell<Cancellation>,
}

impl DraftSetup {
    pub fn frames(
        &self,
        endpoint: &SessionEndpoint,
    ) -> LocalBoxStream<'static, Result<Option<WorktreeSetupSnapshot>, ClientError>> {
        endpoint.subscribe::<WsSubscribeWorktreeSetupRpc>(WorktreeSetupSubscribeInput {
            thread_id: self.target.key.thread.clone(),
        })
    }
}

impl<P: Platform + Clone + 'static> NewThreadRuntime<P> {
    pub(super) fn draft_target(&self, id: &str) -> Option<DraftTarget> {
        if self
            .state
            .destinations
            .borrow()
            .contains_key(&Target::Draft(id.into()))
        {
            return None;
        }
        let document = self.drafts.document();
        let doc = document.borrow();
        let session = &doc["draftThreadsByThreadKey"][id];
        let key = policy::session_key(session)?;
        Some(DraftTarget {
            id: id.into(),
            project: ProjectKey {
                environment: key.environment.clone(),
                project: crate::types::ProjectId(session["projectId"].as_str()?.into()),
            },
            key,
        })
    }

    fn owns_setup(&self, setup: &DraftSetup) -> bool {
        self.state
            .setups
            .borrow()
            .get(&setup.target.id)
            .is_some_and(|current| std::ptr::eq(current.as_ref(), setup))
    }

    pub(super) fn setup_endpoint(
        &self,
        setup: &DraftSetup,
    ) -> Result<SessionEndpoint, ClientError> {
        if !(setup.selected)() || !self.owns_setup(setup) {
            return Err(ClientError::SessionChanged);
        }
        setup
            .binding
            .endpoint(&self.runtime, self.draft_target(&setup.target.id).as_ref())
    }

    pub(super) fn setup_view(&self, id: &str) -> Option<DraftSetupView> {
        let setup = self.state.setups.borrow().get(id)?.clone();
        self.setup_endpoint(&setup).ok()?;
        let snapshot = setup.snapshot.borrow().clone()?;
        let can_cancel = setup.cancellation.get() == Cancellation::Idle
            && snapshot.phase == WorktreeSetupPhase::Running
            && !worktree_setup_agent_started(&snapshot)
            && self.state.busy.borrow().contains(id);
        Some(DraftSetupView {
            snapshot,
            can_cancel,
        })
    }

    pub(super) fn receive_setup(&self, setup: &DraftSetup, frame: Option<WorktreeSetupSnapshot>) {
        // The initial null and the tracker eviction both leave the last settled frame intact.
        let Some(next) = frame else {
            return;
        };
        if self.setup_endpoint(setup).is_err() || next.thread_id != setup.target.key.thread {
            return;
        }
        let mut snapshot = setup.snapshot.borrow_mut();
        if snapshot
            .as_ref()
            .is_some_and(|current| current.sequence >= next.sequence)
        {
            return;
        }
        *snapshot = Some(Rc::new(next));
        self.state.changed.invalidate();
    }

    pub async fn act_on_draft_setup(
        &self,
        id: String,
        snapshot: Rc<WorktreeSetupSnapshot>,
        action: DraftSetupAction,
    ) -> Result<(), ClientError> {
        let setup = self
            .state
            .setups
            .borrow()
            .get(&id)
            .cloned()
            .ok_or(ClientError::SessionChanged)?;
        let endpoint = self.setup_endpoint(&setup)?;
        if setup.cancellation.get() != Cancellation::Idle {
            return Ok(());
        }
        let offered = self
            .setup_view(&id)
            .is_some_and(|view| view.can_cancel && Rc::ptr_eq(&snapshot, &view.snapshot));
        if !offered {
            return Err(ClientError::SessionChanged);
        }
        setup.cancellation.set(Cancellation::Pending);
        self.state.changed.invalidate();
        let result = endpoint
            .command::<WsWorktreeSetupCancelRpc>(WorktreeSetupCancelInput {
                thread_id: setup.target.key.thread.clone(),
            })
            .await
            .map_err(setup_rpc_error);
        let current = self.setup_endpoint(&setup);
        setup.cancellation.set(match &result {
            Ok(reply) if reply.cancelled && current.is_ok() => Cancellation::Cancelled(action),
            Err(ClientError::DeliveryUnknown) => Cancellation::Unknown,
            _ => Cancellation::Idle,
        });
        self.state.changed.invalidate();
        result?;
        current.map(drop)
    }
}

pub(super) fn setup_rpc_error(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        _ => ClientError::DeliveryUnknown,
    }
}
