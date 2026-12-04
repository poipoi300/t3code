//! Port of apps/web/src/components/chat/useComposerResume.ts `onResume`: resumes an interrupted
//! run ("Continue where you left off.") and/or releases the turns held in the thread's queue.
//!
//! Runtime mode follows the composer's draft before continuing an interrupted run.
//! The branch-mismatch case of `persistThreadSettingsForNextTurn` is handled separately.
use std::{cell::RefCell, collections::BTreeSet};
use t3_contracts::orchestration_v2::{
    CommandMessageDispatch, OrchestrationV2Command, OrchestrationV2CreationSource,
    OrchestrationV2RunStatus,
};
use t3_contracts::rpc::WsOrchestrationV2DispatchCommandRpc;

use crate::operations::{self, CommandOutcome, ComposerDispatchMode, OperationQueue};
use crate::optimistic::{ProjectionKey, ViewChange};
use crate::rpc::SessionEndpoint;
use crate::thread_views::threads::execution;
use crate::{ClientError, composition::ClientRuntime, platform::Platform, types::ThreadKey};

const RESUME_TEXT: &str = "Continue where you left off.";

async fn dispatch<P: Platform>(
    platform: &P,
    endpoint: &SessionEndpoint,
    key: &ThreadKey,
    command: OrchestrationV2Command,
) -> Result<(), ClientError> {
    if !endpoint.available::<WsOrchestrationV2DispatchCommandRpc>(&command) {
        return Err(ClientError::PermissionDenied {
            method: "orchestration.dispatchCommand".into(),
        });
    }
    let queue = OperationQueue::for_thread_actions(key.environment.clone());
    let id = queue
        .enqueue::<WsOrchestrationV2DispatchCommandRpc>(
            platform,
            &command,
            ProjectionKey::thread(key.environment.clone(), key.thread.clone()),
            0,
            ViewChange {
                apply: (),
                revert: (),
            },
        )
        .await
        .map_err(super::send_transport::operation_error)?;
    let report = queue
        .dispatch(platform, endpoint, &id)
        .await
        .map_err(super::send_transport::operation_error)?;
    if let Some(error) = report.persistence_error {
        return Err(error);
    }
    match report.outcome {
        CommandOutcome::Accepted { .. } => Ok(()),
        CommandOutcome::Rejected { reason } => Err(ClientError::Rejected {
            message: reason,
            detail: None,
        }),
        CommandOutcome::UnknownAfterDisconnect | CommandOutcome::NotSent => {
            Err(ClientError::Disconnected)
        }
    }
}

#[derive(Default)]
pub(crate) struct Resumes(RefCell<BTreeSet<ThreadKey>>);

struct ResumeGuard<'a>(&'a Resumes, &'a ThreadKey);

impl Drop for ResumeGuard<'_> {
    fn drop(&mut self) {
        self.0.0.borrow_mut().remove(self.1);
    }
}

/// `onResume`. Refuses (Cancelled) when the thread cannot resume or a resume is already running.
pub(crate) async fn resume_thread<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    platform: &P,
    key: &ThreadKey,
    source: OrchestrationV2CreationSource,
    resumes: &Resumes,
) -> Result<(), ClientError> {
    let endpoint = runtime
        .client(&key.environment)
        .and_then(|client| client.session())
        .ok_or(ClientError::Disconnected)?;
    let projection = runtime
        .store()
        .snapshot()
        .environments
        .get(&key.environment)
        .and_then(|environment| environment.threads.get(&key.thread))
        .filter(|thread| thread.status == crate::types::SyncStatus::Live && !thread.resync_required)
        .and_then(|thread| thread.projection.clone())
        .ok_or(ClientError::Cancelled)?;
    let millis =
        |date: &t3_contracts::wire::WireDateTime| crate::time::epoch_ms(&date.0).unwrap_or(0);
    let summary = execution::derive_thread_structure_runtime(&projection, &millis);
    let resumable = execution::derive_resumable_run_id(&projection, summary.as_ref(), &millis);
    let held = projection.runs.iter().any(|run| {
        run.status == OrchestrationV2RunStatus::Queued && run.queue_held == Some(Some(true))
    });
    if !execution::can_resume_thread(&projection.runtime_requests, resumable.as_ref(), held) {
        return Err(ClientError::Cancelled);
    }
    if runtime
        .composer_primary_actions(key)
        .snapshot()
        .is_send_busy
        || runtime.timeline_rewind().rewind_state(key).reverting
        || !resumes.0.borrow_mut().insert(key.clone())
    {
        return Err(ClientError::Cancelled);
    }
    let _resuming = ResumeGuard(resumes, key);
    let queue_resume = || -> Result<OrchestrationV2Command, ClientError> {
        Ok(serde_json::from_value(serde_json::json!({
            "type": "queue.resume",
            "commandId": operations::allocate_command_id(platform, None)?,
            "threadId": key.thread,
        }))?)
    };
    let Some(run) = resumable else {
        return dispatch(platform, &endpoint, key, queue_resume()?).await;
    };
    // Read before the first await, as the web does: the model the composer shows now.
    let models = runtime.composer_models(key);
    let selection = models.snapshot().selection.clone();
    if let Some(settings) = models.next_turn_permissions()?
        && settings.runtime_mode != projection.thread.runtime_mode
    {
        let mode = serde_json::from_value(serde_json::json!({
            "type": "thread.runtime-mode.set",
            "commandId": operations::allocate_command_id(platform, None)?,
            "threadId": key.thread,
            "runtimeMode": settings.runtime_mode,
        }))?;
        dispatch(platform, &endpoint, key, mode).await?;
    }
    let mut input = serde_json::json!({
        "commandId": operations::allocate_command_id(platform, None)?,
        "threadId": key.thread,
        "messageId": operations::allocate_command_id(platform, None)?.0,
        "text": RESUME_TEXT,
        "attachments": [],
        "createdBy": "user",
        "creationSource": source,
        "dispatchMode": {"type": "start_immediately"},
        "manualContinuationOfRunId": run,
    });
    input["modelSelection"] = serde_json::to_value(selection)?;
    let input: CommandMessageDispatch = serde_json::from_value(input)?;
    dispatch(
        platform,
        &endpoint,
        key,
        operations::message_command(input, ComposerDispatchMode::Start),
    )
    .await?;
    if held {
        dispatch(platform, &endpoint, key, queue_resume()?).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::environment::{self, FakeEnvironment, NOW};
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use std::rc::Rc;
    use t3_contracts::provider_policy::RuntimeMode;

    #[test]
    fn resume_dispatches_the_draft_runtime_mode_once_before_continuing() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: crate::composition::Spawner =
            Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        server.set_shell(environment::shell(&[("thread", "Thread")]));
        let mut projection = environment::projection("thread", "Thread", json!([]), json!([]));
        projection["runs"] = json!([{
            "id":"stopped","threadId":"thread","ordinal":1,"providerInstanceId":"codex",
            "modelSelection":{"instanceId":"codex","model":"gpt-5.4"},"providerThreadId":null,
            "userMessageId":"original","rootNodeId":null,"activeAttemptId":null,"status":"interrupted",
            "requestedAt":NOW,"startedAt":NOW,"completedAt":NOW,"checkpointId":null,"contextHandoffId":null
        }]);
        server.set_thread("thread", projection);
        let runtime = ClientRuntime::new(
            server.platform(),
            crate::ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let key = ThreadKey {
            environment: crate::types::EnvironmentId("env".into()),
            thread: crate::types::ThreadId("thread".into()),
        };
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until(runtime.composer_drafts().load()).unwrap();
        runtime.open_thread(&key);
        pool.run_until_stalled();
        runtime
            .composer_models(&key)
            .set_permissions(None, RuntimeMode::ApprovalRequired)
            .unwrap();

        pool.run_until(runtime.resume_thread(&key)).unwrap();
        let calls = server.calls("orchestration.dispatchCommand");
        let [mode, continuation] = calls.as_slice() else {
            panic!("expected one mode change and one continuation: {calls:?}")
        };
        assert_eq!(mode["type"], "thread.runtime-mode.set");
        assert_eq!(mode["runtimeMode"], "approval-required");
        assert_eq!(mode["threadId"], "thread");
        assert_eq!(continuation["manualContinuationOfRunId"], "stopped");
        assert_eq!(continuation["text"], RESUME_TEXT);
    }
}
