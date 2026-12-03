use super::ThreadOperations;
use crate::{
    ClientError,
    operations::{
        CommandOutcome, ComposerDispatchMode, InterruptInput, InterruptPlan, OperationQueue,
        allocate_command_id, interrupt_plan, message_command,
    },
    optimistic::{ProjectionKey, ViewChange},
    platform::{MimeData, Platform},
    rpc::{RpcCallError, RpcEndpoint, RpcMethod, SessionEndpoint},
    services::sessions::SessionBoundAction,
    thread_views::threads::execution::{StopState, present_run_stop},
    types::ThreadKey,
    workspace::{branch::local_checkout_branch_mismatch, vcs::CheckoutKey},
};
use futures::{FutureExt, future::LocalBoxFuture, stream::LocalBoxStream};
use serde_json::json;
use std::{collections::BTreeMap, rc::Rc};
use t3_contracts::{
    base_schemas::{RunId, TrimmedNonEmptyString},
    git::VcsSwitchRefInput,
    orchestration_v2::{OrchestrationV2ForceStopThreadInput, OrchestrationV2ForceStopThreadResult},
    orchestration_v2_id_table::IdOrIndex,
    rpc::{
        RpcMethod as ContractMethod, WsOrchestrationV2DispatchCommandRpc,
        WsOrchestrationV2ForceStopThreadRpc, WsOrchestrationV2GetThreadProjectionRpc,
        WsVcsRefreshStatusPayload, WsVcsRefreshStatusRpc, WsVcsSwitchRefRpc,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoalCommand {
    Resume,
    Clear,
}

impl GoalCommand {
    pub fn text(self) -> &'static str {
        match self {
            Self::Resume => "/goal resume",
            Self::Clear => "/goal clear",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchMismatch {
    pub cwd: String,
    pub thread_branch: String,
    pub current_branch: String,
    pub allow_dirty: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreBranchError {
    #[error(transparent)]
    SwitchCheckout(#[from] ClientError),
    #[error(transparent)]
    UpdateThread(ClientError),
}

/// Captures the session that rendered these actions. The view provides a live route check
/// for commands that wait on outbox storage or a preceding RPC.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadNowBinding {
    key: ThreadKey,
    session: SessionBoundAction<ThreadKey>,
}

pub type CurrentThread = Rc<dyn Fn() -> Option<ThreadKey>>;

struct GuardedEndpoint<'a> {
    endpoint: SessionEndpoint,
    valid: &'a dyn Fn() -> bool,
    failure: std::cell::Cell<Option<ClientError>>,
}

impl RpcEndpoint for GuardedEndpoint<'_> {
    fn destination(&self) -> Option<crate::types::EnvironmentId> {
        self.endpoint.destination()
    }

    fn call<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, ClientError>> {
        self.endpoint.call::<M>(input)
    }

    fn subscribe<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxStream<'static, Result<M::Output, ClientError>> {
        self.endpoint.subscribe::<M>(input)
    }

    fn command<M: RpcMethod>(
        &self,
        input: M::Input,
    ) -> LocalBoxFuture<'_, Result<M::Output, RpcCallError>>
    where
        M::Output: 'static,
    {
        if !(self.valid)() {
            return futures::future::ready(Err(RpcCallError::NotSent(ClientError::SessionChanged)))
                .boxed_local();
        }
        let request = self.endpoint.command::<M>(input);
        async move {
            match request.await {
                Err(RpcCallError::NotSent(_)) => {
                    Err(RpcCallError::NotSent(ClientError::SessionChanged))
                }
                Err(RpcCallError::Rejected(errors)) => {
                    self.failure.set(Some(crate::rpc::rejection(&errors)));
                    Err(RpcCallError::Rejected(errors))
                }
                result => result,
            }
        }
        .boxed_local()
    }
}

impl<P: Platform + Clone + 'static> ThreadOperations<P> {
    pub fn local_thread_error(&self, key: &ThreadKey) -> Option<String> {
        self.state
            .now_memory
            .borrow()
            .local_thread_error(key)
            .map(str::to_owned)
    }

    pub fn set_local_thread_error(&self, key: ThreadKey, error: String) {
        if crate::view_logic::errors::sanitize_thread_error_message(Some(&error)).is_none() {
            self.clear_local_thread_error(&key);
            return;
        }
        self.state
            .now_memory
            .borrow_mut()
            .set_local_thread_error(key, error);
        self.state.actions.notify();
    }

    pub fn clear_local_thread_error(&self, key: &ThreadKey) {
        if self
            .state
            .now_memory
            .borrow_mut()
            .clear_local_thread_error(key)
        {
            self.state.actions.notify();
        }
    }

    pub fn thread_error_dismissed(&self, key: &ThreadKey, error: &str) -> bool {
        self.state
            .now_memory
            .borrow()
            .is_thread_error_dismissed(key, error)
    }

    pub fn dismiss_thread_error(&self, key: ThreadKey, error: String) {
        self.state
            .now_memory
            .borrow_mut()
            .dismiss_thread_error(key, error);
        self.state.actions.notify();
    }

    pub fn branch_mismatch_dismissed(&self, key: &str) -> bool {
        self.state
            .now_memory
            .borrow()
            .is_branch_mismatch_dismissed(Some(key))
    }

    pub fn dismiss_branch_mismatch(&self, key: String) {
        self.state
            .now_memory
            .borrow_mut()
            .dismiss_branch_mismatch(key);
        self.state.actions.notify();
    }

    pub fn bind_now(&self, key: &ThreadKey) -> Option<ThreadNowBinding> {
        Some(ThreadNowBinding {
            key: key.clone(),
            session: self
                .runtime
                .bind_action(&key.environment, key.clone())
                .ok()?,
        })
    }

    pub fn check_now(
        &self,
        binding: &ThreadNowBinding,
        current: Option<&ThreadKey>,
    ) -> Result<(), ClientError> {
        binding.session.check(&self.runtime, current)
    }

    pub fn can_force_stop_now(&self, key: &ThreadKey) -> bool {
        self.endpoint(&key.environment).is_ok_and(|endpoint| {
            endpoint.available::<WsOrchestrationV2ForceStopThreadRpc>(
                &OrchestrationV2ForceStopThreadInput {
                    thread_id: key.thread.clone(),
                    run_id: None,
                },
            )
        }) && self
            .runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)
            .and_then(|environment| environment.config.as_ref())
            .is_some_and(|config| config.environment.capabilities.thread_force_stop == Some(true))
    }

    async fn now_command<M: ContractMethod>(
        &self,
        binding: &ThreadNowBinding,
        current: &CurrentThread,
        input: M::Payload,
        still_valid: impl Fn() -> bool,
    ) -> Result<M::Success, ClientError>
    where
        M::Success: 'static,
    {
        let endpoint = binding
            .session
            .endpoint(&self.runtime, current().as_ref())?;
        let key = &binding.key;
        let valid = || self.check_now(binding, current().as_ref()).is_ok() && still_valid();
        let endpoint = GuardedEndpoint {
            endpoint,
            valid: &valid,
            failure: Default::default(),
        };
        let generation = self
            .runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)
            .and_then(|environment| environment.threads.get(&key.thread))
            .map_or(0, |state| state.generation);
        let projection = ProjectionKey::thread(key.environment.clone(), key.thread.clone());
        let queue = OperationQueue::for_thread_actions(key.environment.clone());
        let id = if M::TAG == WsOrchestrationV2DispatchCommandRpc::TAG {
            queue
                .enqueue::<M>(
                    &self.platform,
                    &input,
                    projection,
                    generation,
                    ViewChange {
                        apply: (),
                        revert: (),
                    },
                )
                .await
        } else {
            queue
                .enqueue_thread_rpc::<M>(&self.platform, &input, projection, generation)
                .await
        }
        .map_err(super::actions::operation_error)?;
        let report = queue
            .deliver::<M>(&self.platform, &endpoint, &id, |_| None)
            .await
            .map_err(super::actions::operation_error)?;
        match report.outcome {
            CommandOutcome::Accepted { value, .. } => Ok(value),
            CommandOutcome::NotSent => Err(ClientError::SessionChanged),
            CommandOutcome::UnknownAfterDisconnect => Err(ClientError::DeliveryUnknown),
            CommandOutcome::Rejected { reason } => {
                Err(endpoint.failure.take().unwrap_or(ClientError::Rejected {
                    message: reason,
                    detail: None,
                }))
            }
        }
    }

    pub async fn force_stop_now(
        &self,
        binding: &ThreadNowBinding,
        current: &CurrentThread,
        run: RunId,
    ) -> Result<OrchestrationV2ForceStopThreadResult, ClientError> {
        self.check_now(binding, current().as_ref())?;
        let key = &binding.key;
        let can_stop = || {
            self.can_force_stop_now(key)
                && self.projection_for_now(key).is_some_and(|projection| {
                    present_run_stop(&projection).is_some_and(|stop| {
                        stop.state == StopState::Unresponsive
                            && stop.run_id == IdOrIndex::Id(run.clone())
                            && (!stop.background
                                || !stoppable_background_tasks(&projection).is_empty())
                    })
                })
        };
        if !can_stop() {
            return Err(ClientError::SessionChanged);
        }
        self.now_command::<WsOrchestrationV2ForceStopThreadRpc>(
            binding,
            current,
            OrchestrationV2ForceStopThreadInput {
                thread_id: key.thread.clone(),
                run_id: Some(run.clone()),
            },
            can_stop,
        )
        .await
    }

    pub async fn goal_now(
        &self,
        binding: &ThreadNowBinding,
        current: &CurrentThread,
        goal_command: GoalCommand,
    ) -> Result<(), ClientError> {
        self.check_now(binding, current().as_ref())?;
        let key = &binding.key;
        let shell = self.thread_shell(key).ok_or(ClientError::SessionChanged)?;
        let objective = shell
            .goal
            .as_ref()
            .and_then(Option::as_ref)
            .map(|goal| goal.objective.clone())
            .ok_or(ClientError::SessionChanged)?;
        let allows_goal = || {
            let working = self
                .projection_for_now(key)
                .as_deref()
                .is_some_and(|projection| {
                    projection.runs.iter().any(|run| {
                        crate::thread_views::threads::execution::activity_status(&run.status)
                    })
                });
            self.thread_shell(key)
                .and_then(|shell| shell.goal.clone().flatten())
                .is_some_and(|goal| goal.objective == objective && (goal_command == GoalCommand::Clear
                    || (!working && crate::thread_views::threads::execution_presentation::present_provider_goal(&goal, working, |_| String::new()).can_resume)))
                && self.runtime.messages(&key.environment).is_none_or(|service| {
                    !service.pending_messages(key).iter().any(|message| matches!(
                        message.state,
                        crate::thread_views::composer::send::SendState::Preparing | crate::thread_views::composer::send::SendState::Dispatching
                    ))
                })
        };
        if !allows_goal() {
            return Err(ClientError::SessionChanged);
        }
        let models = self.runtime.composer_models(key).snapshot();
        if !models.providers.iter().any(|provider| {
            provider.enabled
                && provider.available
                && provider.snapshot.instance_id == models.selection.instance_id
        }) {
            return Err(Self::refused("The selected provider is unavailable."));
        }
        self.clear_local_thread_error(key);
        let branch = self.runtime.git_panel().local_checkout_branch(key);
        let draft_mode = {
            let drafts = self.runtime.composer_drafts();
            let id = drafts.editor_draft_key(key);
            let document = drafts.document();
            let document = document.borrow();
            serde_json::from_value::<t3_contracts::provider_policy::RuntimeMode>(
                document["draftsByThreadKey"][id]["runtimeMode"].clone(),
            )
            .ok()
        };
        let mut changes = Vec::new();
        if let Some(branch) = branch.filter(|branch| {
            shell
                .branch
                .as_ref()
                .is_some_and(|previous| &previous.0 != branch)
        }) {
            changes.push(json!({
                "type":"thread.metadata.update", "branch":branch, "expectedBranch":shell.branch, "expectedWorktreePath":null
            }));
        }
        if let Some(mode) = draft_mode.filter(|mode| *mode != shell.runtime_mode) {
            changes.push(json!({"type":"thread.runtime-mode.set", "runtimeMode":mode}));
        }
        if shell.interaction_mode != t3_contracts::provider_policy::ProviderInteractionMode::Default
        {
            changes
                .push(json!({"type":"thread.interaction-mode.set", "interactionMode":"default"}));
        }
        for mut change in changes {
            change["commandId"] = json!(allocate_command_id(&self.platform, None)?);
            change["threadId"] = json!(key.thread);
            self.now_command::<WsOrchestrationV2DispatchCommandRpc>(
                binding,
                current,
                serde_json::from_value(change)?,
                &allows_goal,
            )
            .await?;
        }
        let command = message_command(
            serde_json::from_value(json!({
                "commandId": allocate_command_id(&self.platform, None)?,
                "threadId": key.thread,
                "messageId": allocate_command_id(&self.platform, None)?,
                "text": goal_command.text(),
                "attachments": [],
                "modelSelection": models.selection,
                "createdBy": "user",
                "creationSource": self.runtime.creation_source(),
                "dispatchMode": {"type":"start_immediately"},
            }))?,
            ComposerDispatchMode::Auto,
        );
        self.now_command::<WsOrchestrationV2DispatchCommandRpc>(
            binding,
            current,
            command,
            allows_goal,
        )
        .await?;
        Ok(())
    }

    fn projection_for_now(
        &self,
        key: &ThreadKey,
    ) -> Option<Rc<t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection>> {
        self.runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)?
            .threads
            .get(&key.thread)
            .filter(|state| state.status == crate::types::SyncStatus::Live)?
            .projection
            .clone()
    }

    pub async fn stop_background_now(
        &self,
        binding: &ThreadNowBinding,
        current: &CurrentThread,
    ) -> Result<(), ClientError> {
        let endpoint = binding
            .session
            .endpoint(&self.runtime, current().as_ref())?;
        let key = &binding.key;
        let projection = self
            .projection_for_now(key)
            .ok_or(ClientError::SessionChanged)?;
        let tasks = stoppable_background_tasks(&projection);
        if tasks.is_empty() {
            return Err(ClientError::SessionChanged);
        }
        let is_still_background_work = || {
            self.projection_for_now(key).is_some_and(|projection| {
                stoppable_background_tasks(&projection)
                    .iter()
                    .any(|candidate| tasks.contains(candidate))
            })
        };
        let supports = self
            .runtime
            .store()
            .snapshot()
            .environments
            .get(&key.environment)
            .and_then(|environment| environment.config.as_ref())
            .is_some_and(|config| config.environment.capabilities.thread_stop == Some(true));
        let input = InterruptInput {
            command_id: allocate_command_id(&self.platform, None)?,
            thread_id: key.thread.clone(),
            run_id: None,
            subagent_id: None,
            legacy_turn_id: None,
        };
        let mut projections = BTreeMap::from([(key.thread.clone(), projection)]);
        let plans = loop {
            match interrupt_plan(&input, supports, &projections)? {
                InterruptPlan::Ready(plans) => break plans,
                InterruptPlan::NeedProjection(thread) => {
                    self.check_now(binding, current().as_ref())?;
                    let projection = endpoint
                        .call::<WsOrchestrationV2GetThreadProjectionRpc>(serde_json::from_value(
                            json!({"threadId":thread}),
                        )?)
                        .await?;
                    projections.insert(thread, Rc::new(projection));
                }
            }
        };
        for plan in plans {
            let result = self
                .now_command::<WsOrchestrationV2DispatchCommandRpc>(
                    binding,
                    current,
                    plan.command,
                    &is_still_background_work,
                )
                .await;
            if !plan.best_effort
                || matches!(
                    result,
                    Err(ClientError::SessionChanged | ClientError::DeliveryUnknown)
                )
            {
                result?;
            }
        }
        Ok(())
    }

    pub async fn restore_branch_now(
        &self,
        binding: &ThreadNowBinding,
        current: &CurrentThread,
        mismatch: &BranchMismatch,
    ) -> Result<(), RestoreBranchError> {
        let endpoint = binding
            .session
            .endpoint(&self.runtime, current().as_ref())?;
        let git = self.runtime.git_panel();
        let target = CheckoutKey {
            environment: binding.key.environment.clone(),
            cwd: mismatch.cwd.clone(),
        };
        let (checkout, _lease) = git.lock_checkout(&target).await;
        let checkout_current: CurrentThread = {
            let key = binding.key.clone();
            let generation = binding.session.generation();
            let mismatch = mismatch.clone();
            let current = current.clone();
            Rc::new(move || {
                let context = git.workspace_context(&key, None)?;
                let status = checkout.status.last_value_for_session(generation)?;
                if context.project.workspace_root.0 != mismatch.cwd
                    || !status.is_repo
                    || (status.has_working_tree_changes && !mismatch.allow_dirty)
                    || local_checkout_branch_mismatch(
                        context.env_mode,
                        context.worktree_path.as_deref(),
                        context.branch.as_deref(),
                        status.ref_name.as_ref().map(|r| r.0.as_str()),
                    ) != Some((
                        mismatch.thread_branch.as_str(),
                        mismatch.current_branch.as_str(),
                    ))
                {
                    return None;
                }
                current()
            })
        };
        let switched = self
            .now_command::<WsVcsSwitchRefRpc>(
                binding,
                &checkout_current,
                VcsSwitchRefInput {
                    cwd: TrimmedNonEmptyString(mismatch.cwd.clone()),
                    ref_name: TrimmedNonEmptyString(mismatch.thread_branch.clone()),
                },
                || true,
            )
            .await?;
        let branch = switched.ref_name.map(|name| name.0);
        let result = async {
            if let Some(branch) = branch.filter(|branch| branch != &mismatch.thread_branch) {
                let command = serde_json::from_value(json!({
                    "type":"thread.metadata.update",
                    "commandId":allocate_command_id(&self.platform, None)?,
                    "threadId":binding.key.thread, "branch":branch, "worktreePath":null
                }))?;
                self.now_command::<WsOrchestrationV2DispatchCommandRpc>(
                    binding,
                    current,
                    command,
                    || true,
                )
                .await?;
            }
            Ok(())
        }
        .await
        .map_err(RestoreBranchError::UpdateThread);
        let _ = endpoint
            .call::<WsVcsRefreshStatusRpc>(WsVcsRefreshStatusPayload {
                cwd: TrimmedNonEmptyString(mismatch.cwd.clone()),
                local_only: None,
            })
            .await;
        result
    }

    pub fn copy_now_text(&self, text: String) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let platform = self.platform.clone();
        async move {
            platform
                .clipboard_write(vec![MimeData {
                    mime: "text/plain".into(),
                    bytes: text.into_bytes(),
                }])
                .await?;
            Ok(())
        }
        .boxed_local()
    }
}

fn stoppable_background_tasks(
    projection: &t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection,
) -> Vec<String> {
    if projection
        .runs
        .iter()
        .any(|run| crate::thread_views::threads::execution::interruptible_status(&run.status))
    {
        return Vec::new();
    }
    crate::view_logic::chat_view::derive_thread_pending_background_tasks(Some(projection), |at| {
        crate::time::epoch_ms(&at.0).unwrap_or_default()
    })
    .unwrap_or_default()
    .iter()
    .map(|task| crate::thread_views::threads::pending_work::task_id(task).to_owned())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::{ClientRuntime, Spawner},
        operations::THREAD_OUTBOX_NAMESPACE,
        platform::{Storage, StorageArea},
        testing::environment::{EnvironmentPlatform, FakeEnvironment, projection, shell},
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    use t3_rpc::CallKind;

    const FORCE: &str = WsOrchestrationV2ForceStopThreadRpc::TAG;
    const DISPATCH: &str = WsOrchestrationV2DispatchCommandRpc::TAG;
    const SWITCH: &str = WsVcsSwitchRefRpc::TAG;
    const AT: &str = "2026-11-13T12:00:00.000Z";

    struct Fixture {
        pool: LocalPool,
        server: FakeEnvironment,
        client: ClientRuntime<EnvironmentPlatform>,
        service: ThreadOperations<EnvironmentPlatform>,
        key: ThreadKey,
        binding: ThreadNowBinding,
        current: CurrentThread,
        spawn: Spawner,
    }

    impl Fixture {
        fn new(status: &str, unresponsive: bool, scopes: &[&str]) -> Self {
            let mut pool = LocalPool::new();
            let executor = pool.spawner();
            let spawn: Spawner =
                Rc::new(move |future| executor.spawn_local(future).expect("spawn test task"));
            let server = FakeEnvironment::new("now", spawn.clone());
            server.set_permissions(scopes);
            server.register(FORCE, CallKind::Unary);
            server.register(SWITCH, CallKind::Unary);
            server.register(
                t3_contracts::rpc::WsSubscribeVcsStatusRpc::TAG,
                CallKind::Stream,
            );
            server.edit_config(|config| {
                let mut provider: serde_json::Value = serde_json::from_str(
                    include_str!("../../../../../fixtures/samples/ServerProvider.jsonl")
                        .lines()
                        .next()
                        .expect("sample"),
                )
                .expect("provider");
                provider["instanceId"] = json!("codex");
                provider["driver"] = json!("codex");
                provider["enabled"] = json!(true);
                provider["availability"] = serde_json::Value::Null;
                config["providers"] = json!([provider]);
                config["environment"]["capabilities"]["threadForceStop"] = json!(true);
                config["environment"]["capabilities"]["threadStop"] = json!(true);
            });
            let mut shell = shell(&[("thread", "Now test")]);
            shell["threads"][0]["goal"] = json!({"status":"paused","objective":"Keep working"});
            shell["threads"][0]["branch"] = json!("feature/now");
            server.set_shell(shell);
            let mut thread = projection("thread", "Now test", json!([]), json!([]));
            thread["runs"] = json!([{
                "id":"run","threadId":"thread","ordinal":1,"status":status,
                "providerInstanceId":"codex","modelSelection":{"instanceId":"codex","model":"gpt-5.4"},
                "providerThreadId":null,"userMessageId":"message","rootNodeId":null,"activeAttemptId":null,
                "requestedAt":AT,"startedAt":AT,"completedAt":null,"checkpointId":null,"contextHandoffId":null
            }]);
            if status == "running" || unresponsive {
                let mut item = json!({
                    "id":"stop","type":"run_interrupt_request","threadId":"thread","runId":"run",
                    "nodeId":null,"providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,
                    "parentItemId":null,"ordinal":1,"status":"completed","title":null,
                    "startedAt":AT,"completedAt":AT,"updatedAt":AT,"message":"Stop requested"
                });
                if unresponsive {
                    item["unresponsiveAt"] = json!("2026-11-13T12:00:15.000Z");
                }
                thread["turnItems"] = json!([item]);
            } else {
                thread["turnItems"] = json!([{
                    "id":"command","type":"command_execution","threadId":"thread","runId":"run",
                    "nodeId":null,"providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,
                    "parentItemId":null,"ordinal":1,"status":"running","title":null,
                    "startedAt":AT,"completedAt":null,"updatedAt":AT,"input":"cargo check"
                }]);
            }
            server.set_thread("thread", thread);
            let client = ClientRuntime::new(
                server.platform(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn.clone(),
            );
            let environment = pool.run_until(client.pair(server.pairing())).expect("pair");
            let key = ThreadKey {
                environment,
                thread: crate::types::ThreadId("thread".into()),
            };
            client.open_thread(&key);
            pool.run_until_stalled();
            let service = client.thread_actions();
            let binding = service.bind_now(&key).expect("live session");
            let selected = key.clone();
            let current: CurrentThread = Rc::new(move || Some(selected.clone()));
            Self {
                pool,
                server,
                client,
                service,
                key,
                binding,
                current,
                spawn,
            }
        }
    }

    #[test]
    fn force_stop_requires_unresponsive_run_and_permission_and_sends_its_id() {
        for (unresponsive, allowed, selected_run, sends) in [
            (false, true, "run", false),
            (true, false, "run", false),
            (true, true, "other", false),
            (true, true, "run", true),
        ] {
            let scopes: &[&str] = if allowed {
                &["orchestration:read", "orchestration:operate"]
            } else {
                &["orchestration:read"]
            };
            let mut fixture = Fixture::new("running", unresponsive, scopes);
            assert_eq!(fixture.service.can_force_stop_now(&fixture.key), allowed);
            fixture.server.reply(
                FORCE,
                Ok(json!({"outcome":"released","sharedWithThreadIds":[]})),
            );
            let result = fixture.pool.run_until(fixture.service.force_stop_now(
                &fixture.binding,
                &fixture.current,
                RunId(selected_run.into()),
            ));
            if sends {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(
                    fixture.server.calls(FORCE),
                    vec![json!({"threadId":"thread","runId":"run"})]
                );
            } else {
                assert!(matches!(result, Err(ClientError::SessionChanged)));
                assert!(fixture.server.calls(FORCE).is_empty());
            }
        }
    }

    #[test]
    fn force_stop_requires_the_advertised_capability() {
        let fixture = Fixture::new(
            "running",
            true,
            &["orchestration:read", "orchestration:operate"],
        );
        let store = fixture.client.store();
        let snapshot = store.snapshot();
        let environment = &snapshot.environments[&fixture.key.environment];
        let mut config = environment
            .config
            .as_deref()
            .expect("server config")
            .clone();
        config.environment.capabilities.thread_force_stop = None;
        assert!(store.set_config(&fixture.key.environment, environment.session, config));
        assert!(!fixture.service.can_force_stop_now(&fixture.key));
    }

    #[test]
    fn dismissing_an_error_is_scoped_to_the_thread_and_its_raw_payload() {
        let fixture = Fixture::new("completed", false, &["orchestration:read"]);
        let error = r#"{"error":{"message":"Failed"}}"#;
        fixture
            .service
            .set_local_thread_error(fixture.key.clone(), error.into());
        assert_eq!(
            fixture.service.local_thread_error(&fixture.key).as_deref(),
            Some(error)
        );
        fixture
            .service
            .dismiss_thread_error(fixture.key.clone(), error.into());
        assert!(fixture.service.local_thread_error(&fixture.key).is_none());
        assert!(fixture.service.thread_error_dismissed(&fixture.key, error));
        assert!(
            !fixture
                .service
                .thread_error_dismissed(&fixture.key, "Failed")
        );
        let mut other = fixture.key.clone();
        other.environment.0.push_str("-other");
        assert!(!fixture.service.thread_error_dismissed(&other, error));
    }

    #[test]
    fn force_stop_refuses_when_background_work_has_already_finished() {
        let mut fixture = Fixture::new(
            "completed",
            true,
            &["orchestration:read", "orchestration:operate"],
        );
        let result = fixture.pool.run_until(fixture.service.force_stop_now(
            &fixture.binding,
            &fixture.current,
            RunId("run".into()),
        ));
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{result:?}"
        );
        assert!(fixture.server.calls(FORCE).is_empty());
    }

    #[test]
    fn a_selection_change_while_the_goal_is_staged_refuses_before_sending() {
        let mut fixture = Fixture::new(
            "completed",
            false,
            &["orchestration:read", "orchestration:operate"],
        );
        let reads = std::cell::Cell::new(0);
        let key = fixture.key.clone();
        let current: CurrentThread = Rc::new(move || {
            reads.set(reads.get() + 1);
            (reads.get() <= 2).then(|| key.clone())
        });
        let result = fixture.pool.run_until(fixture.service.goal_now(
            &fixture.binding,
            &current,
            GoalCommand::Clear,
        ));
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{result:?}"
        );
        assert!(fixture.server.calls(DISPATCH).is_empty());
        assert!(
            fixture
                .pool
                .run_until(
                    fixture
                        .server
                        .platform()
                        .list(StorageArea::Ordinary, THREAD_OUTBOX_NAMESPACE.into())
                )
                .expect("outbox")
                .is_empty()
        );
    }

    #[test]
    fn goals_use_message_dispatch_and_leave_the_draft_alone() {
        let mut fixture = Fixture::new(
            "completed",
            false,
            &["orchestration:read", "orchestration:operate"],
        );
        let drafts = fixture.client.composer_drafts();
        drafts
            .set_prompt(&fixture.key, "Unsent draft".into(), 12)
            .expect("edit draft");
        for command in [GoalCommand::Resume, GoalCommand::Clear] {
            fixture
                .pool
                .run_until(
                    fixture
                        .service
                        .goal_now(&fixture.binding, &fixture.current, command),
                )
                .expect("goal command");
        }
        assert_eq!(&*drafts.view(&fixture.key).prompt, "Unsent draft");
        let calls = fixture.server.calls(DISPATCH);
        assert_eq!(calls.len(), 2);
        for (payload, text) in calls.iter().zip(["/goal resume", "/goal clear"]) {
            assert_eq!(payload["type"], "message.dispatch");
            assert_eq!(payload["deliveryIntent"], "auto");
            assert_eq!(payload["threadId"], "thread");
            assert_eq!(payload["text"], text);
        }
    }

    #[test]
    fn background_stop_uses_thread_stop_and_rechecks_active_runs() {
        for status in ["running", "completed"] {
            let mut fixture = Fixture::new(
                status,
                false,
                &["orchestration:read", "orchestration:operate"],
            );
            let result = fixture.pool.run_until(
                fixture
                    .service
                    .stop_background_now(&fixture.binding, &fixture.current),
            );
            if status == "running" {
                assert!(matches!(result, Err(ClientError::SessionChanged)));
                assert!(fixture.server.calls(DISPATCH).is_empty());
            } else {
                assert!(result.is_ok(), "{result:?}");
                assert_eq!(fixture.server.calls(DISPATCH)[0]["type"], "thread.stop");
            }
        }
    }

    #[test]
    fn background_stop_refuses_if_a_foreground_run_appears_during_staging() {
        let mut fixture = Fixture::new(
            "completed",
            false,
            &["orchestration:read", "orchestration:operate"],
        );
        let reads = std::cell::Cell::new(0);
        let client = fixture.client.clone();
        let key = fixture.key.clone();
        let current: CurrentThread = Rc::new(move || {
            reads.set(reads.get() + 1);
            if reads.get() == 3 {
                let session = client.store().snapshot().environments[&key.environment].session;
                client.store().update_thread(&key, session, |state| {
                    let projection =
                        Rc::make_mut(state.projection.as_mut().expect("live projection"));
                    projection.runs[0].status =
                        t3_contracts::orchestration_v2::OrchestrationV2RunStatus::Running;
                    true
                });
            }
            Some(key.clone())
        });
        let result = fixture.pool.run_until(
            fixture
                .service
                .stop_background_now(&fixture.binding, &current),
        );
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{result:?}"
        );
        assert!(fixture.server.calls(DISPATCH).is_empty());
    }

    fn change_while_goal_settings_are_saving(
        fixture: &mut Fixture,
        command: GoalCommand,
        update: impl FnOnce(&Fixture, crate::types::Generation),
    ) {
        let store = fixture.client.store();
        let key = &fixture.key;
        let session = store.snapshot().environments[&key.environment].session;
        store.update_shell(&key.environment, session, |state| {
            let shell = Rc::make_mut(state.snapshot.as_mut().expect("live shell"));
            shell.threads[0].interaction_mode =
                t3_contracts::provider_policy::ProviderInteractionMode::Plan;
            true
        });

        let reply = fixture.server.defer_reply(DISPATCH);
        let service = fixture.service.clone();
        let binding = fixture.binding.clone();
        let current = fixture.current.clone();
        let (send, receive) = futures::channel::oneshot::channel();
        (fixture.spawn)(
            async move {
                send.send(service.goal_now(&binding, &current, command).await)
                    .expect("observe result");
            }
            .boxed_local(),
        );
        fixture.pool.run_until_stalled();
        let settings = fixture.server.calls(DISPATCH);
        assert_eq!(settings.len(), 1);
        assert_eq!(settings[0]["type"], "thread.interaction-mode.set");

        update(fixture, session);
        reply
            .send(Ok(json!({"sequence":2})))
            .expect("release saved settings");
        let result = fixture
            .pool
            .run_until(receive)
            .expect("observe goal result");
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{result:?}"
        );
        assert_eq!(fixture.server.calls(DISPATCH), settings);
    }

    #[test]
    fn goal_resume_refuses_if_a_run_starts_while_settings_are_saving() {
        let mut fixture = Fixture::new(
            "completed",
            false,
            &["orchestration:read", "orchestration:operate"],
        );
        change_while_goal_settings_are_saving(
            &mut fixture,
            GoalCommand::Resume,
            |fixture, session| {
                fixture
                    .client
                    .store()
                    .update_thread(&fixture.key, session, |state| {
                        let projection =
                            Rc::make_mut(state.projection.as_mut().expect("live projection"));
                        projection.runs[0].status =
                            t3_contracts::orchestration_v2::OrchestrationV2RunStatus::Running;
                        true
                    });
            },
        );
    }

    #[test]
    fn goal_commands_refuse_if_the_objective_changes_while_settings_are_saving() {
        for command in [GoalCommand::Resume, GoalCommand::Clear] {
            let mut fixture = Fixture::new(
                "completed",
                false,
                &["orchestration:read", "orchestration:operate"],
            );
            change_while_goal_settings_are_saving(&mut fixture, command, |fixture, session| {
                fixture
                    .client
                    .store()
                    .update_shell(&fixture.key.environment, session, |state| {
                        let shell = Rc::make_mut(state.snapshot.as_mut().expect("live shell"));
                        let goal = shell.threads[0].goal.as_mut().unwrap().as_mut().unwrap();
                        goal.objective.0 = "Keep the new goal".into();
                        true
                    });
            });
        }
    }

    #[test]
    fn restore_branch_checks_thread_checkout_and_sends_the_recorded_branch() {
        let mut fixture = Fixture::new(
            "completed",
            false,
            &[
                "orchestration:read",
                "orchestration:operate",
                "source-control:write",
            ],
        );
        use t3_contracts::rpc::WsSubscribeVcsStatusRpc;
        fixture.server.stream_snapshot(
            WsSubscribeVcsStatusRpc::TAG,
            vec![json!({
                "_tag":"localUpdated", "local":{"isRepo":true,"hasPrimaryRemote":false,
                "isDefaultRef":true,"refName":"main","hasWorkingTreeChanges":true,
                "workingTree":{"files":[],"insertions":1,"deletions":0}}
            })],
        );
        let _checkout = fixture.client.git_panel().branch_selector(&fixture.key);
        fixture.pool.run_until_stalled();
        let mut mismatch = BranchMismatch {
            cwd: "/other".into(),
            thread_branch: "feature/now".into(),
            current_branch: "main".into(),
            allow_dirty: true,
        };
        assert!(matches!(
            fixture.pool.run_until(fixture.service.restore_branch_now(
                &fixture.binding,
                &fixture.current,
                &mismatch
            )),
            Err(RestoreBranchError::SwitchCheckout(
                ClientError::SessionChanged
            ))
        ));
        assert!(fixture.server.calls(SWITCH).is_empty());
        mismatch.cwd = "/workspace/project".into();
        mismatch.allow_dirty = false;
        assert!(matches!(
            fixture.pool.run_until(fixture.service.restore_branch_now(
                &fixture.binding,
                &fixture.current,
                &mismatch
            )),
            Err(RestoreBranchError::SwitchCheckout(
                ClientError::SessionChanged
            ))
        ));
        assert!(fixture.server.calls(SWITCH).is_empty());
        mismatch.allow_dirty = true;
        fixture
            .server
            .reply(SWITCH, Ok(json!({"refName":"feature/now"})));
        fixture
            .pool
            .run_until(fixture.service.restore_branch_now(
                &fixture.binding,
                &fixture.current,
                &mismatch,
            ))
            .expect("restore branch");
        assert_eq!(
            fixture.server.calls(SWITCH),
            vec![json!({"cwd":"/workspace/project","refName":"feature/now"})]
        );
        assert!(fixture.server.calls(DISPATCH).is_empty());
    }

    #[test]
    fn a_lost_force_stop_reply_is_unknown_and_never_replayed() {
        let mut fixture = Fixture::new(
            "running",
            true,
            &["orchestration:read", "orchestration:operate"],
        );
        let _reply = fixture.server.defer_reply(FORCE);
        let service = fixture.service.clone();
        let binding = fixture.binding.clone();
        let current = fixture.current.clone();
        let (send, receive) = futures::channel::oneshot::channel();
        (fixture.spawn)(
            async move {
                send.send(
                    service
                        .force_stop_now(&binding, &current, RunId("run".into()))
                        .await,
                )
                .expect("observe result");
            }
            .boxed_local(),
        );
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(FORCE).len(), 1);
        fixture.server.disconnect_sockets();
        let result = fixture.pool.run_until(receive).expect("result");
        assert!(
            matches!(result, Err(ClientError::DeliveryUnknown)),
            "{result:?}"
        );
        let keys = fixture
            .pool
            .run_until(
                fixture
                    .server
                    .platform()
                    .list(StorageArea::Ordinary, THREAD_OUTBOX_NAMESPACE.into()),
            )
            .expect("outbox");
        assert_eq!(keys.len(), 1);
        assert!(matches!(
            fixture.pool.run_until(fixture.service.force_stop_now(
                &fixture.binding,
                &fixture.current,
                RunId("run".into())
            )),
            Err(ClientError::SessionChanged)
        ));
        let restarted = ClientRuntime::new(
            fixture.server.platform(),
            ClientStore::default(),
            fixture.client.creation_source(),
            fixture.spawn.clone(),
        );
        fixture
            .pool
            .run_until(restarted.restore())
            .expect("restore");
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(FORCE).len(), 1);
    }
}
