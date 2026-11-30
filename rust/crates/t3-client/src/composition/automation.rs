use super::*;
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::ScheduledTaskId,
    orchestration_v2::OrchestrationV2ArchivedShellSnapshot,
    rpc::{
        Empty, WsOrchestrationV2GetArchivedShellSnapshotRpc, WsScheduledTasksDeleteRpc,
        WsScheduledTasksRunNowRpc, WsScheduledTasksSetEnabledRpc, WsScheduledTasksSubscribeRpc,
        WsScheduledTasksUpsertRpc,
    },
    scheduled_task::{
        ScheduledTask, ScheduledTaskDeleteInput, ScheduledTaskListInput, ScheduledTaskListResult,
        ScheduledTaskSetEnabledInput, ScheduledTaskUpsertInput,
    },
};

pub enum ScheduledTaskAction {
    Save(Box<ScheduledTaskUpsertInput>),
    SetEnabled { id: ScheduledTaskId, enabled: bool },
    RunNow(ScheduledTaskId),
    Delete(ScheduledTaskId),
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn scheduled_tasks(
        &self,
        environment: &EnvironmentId,
    ) -> QueryLease<ScheduledTaskListResult> {
        self.share_query::<WsScheduledTasksSubscribeRpc>(
            environment,
            &ScheduledTaskListInput {},
            ResourcePolicy::default(),
            |resource| {
                let sessions = self
                    .query_connections(environment)
                    .map(|connection| connection.session)
                    .boxed_local();
                let host = self.inner.platform.clone();
                let target = environment.clone();
                async move {
                    let _ = crate::services::sessions::follow_resource::<
                        WsScheduledTasksSubscribeRpc,
                        _,
                        _,
                    >(
                        &resource,
                        &host,
                        target,
                        sessions,
                        ScheduledTaskListInput {},
                        |_| false,
                    )
                    .await;
                    resource.close();
                }
                .boxed_local()
            },
        )
    }

    pub fn live_scheduled_tasks(
        &self,
        environment: &EnvironmentId,
    ) -> Option<Rc<ScheduledTaskListResult>> {
        self.mounted_query::<ScheduledTaskListResult>(&query_identity::<
            WsScheduledTasksSubscribeRpc,
        >(
            environment, &ScheduledTaskListInput {}
        ))?
        .resource()
        .snapshot_for_session(self.automation_session(environment))
        .value
    }

    pub fn automation_session(&self, environment: &EnvironmentId) -> Option<Generation> {
        let client = self.client(environment)?;
        client.session()?;
        client.store().session_generation(environment)
    }

    pub fn can_manage_scheduled_tasks(&self, environment: &EnvironmentId) -> bool {
        self.client(environment)
            .and_then(|client| client.session())
            .and_then(|session| session.grants_scope(AuthEnvironmentScope::OrchestrationOperate))
            == Some(true)
    }

    pub fn scheduled_task_action_after(
        &self,
        environment: EnvironmentId,
        task: &ScheduledTask,
        action: ScheduledTaskAction,
        confirmation: LocalBoxFuture<'static, Result<(), ClientError>>,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let identity = |task: &ScheduledTask| {
            (
                task.id.clone(),
                task.created_at.clone(),
                task.project_id.clone(),
                task.schedule.clone(),
                task.title.clone(),
                task.prompt.clone(),
            )
        };
        let id = task.id.clone();
        let binding = match &action {
            ScheduledTaskAction::RunNow(target) | ScheduledTaskAction::Delete(target)
                if target == &id =>
            {
                self.bind_action(&environment, identity(task))
            }
            _ => Err(ClientError::InvalidPayload(
                "scheduled task confirmation target".into(),
            )),
        };
        let runtime = self.clone();
        async move {
            confirmation.await?;
            let live = runtime.live_scheduled_tasks(&environment);
            let current = live
                .as_ref()
                .and_then(|data| data.tasks.iter().find(|task| task.id == id))
                .map(identity);
            binding?.check(&runtime, current.as_ref())?;
            runtime.scheduled_task_action(environment, action).await
        }
        .boxed_local()
    }

    pub fn scheduled_task_action(
        &self,
        environment: EnvironmentId,
        action: ScheduledTaskAction,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let client = self.clone();
        async move {
            let endpoint = Rc::new(
                client
                    .client(&environment)
                    .and_then(|client| client.session())
                    .ok_or(ClientError::Disconnected)?,
            );
            let generation = client
                .store()
                .snapshot()
                .environments
                .get(&environment)
                .ok_or(ClientError::Disconnected)?
                .session;
            let commands = &client.inner.commands;
            commands.ensure_session(&environment, generation);
            match action {
                ScheduledTaskAction::Save(input) => {
                    run_command::<WsScheduledTasksUpsertRpc>(
                        commands,
                        environment,
                        endpoint,
                        *input,
                    )
                    .await
                }
                ScheduledTaskAction::SetEnabled { id, enabled } => {
                    run_command::<WsScheduledTasksSetEnabledRpc>(
                        commands,
                        environment,
                        endpoint,
                        ScheduledTaskSetEnabledInput { id, enabled },
                    )
                    .await
                }
                ScheduledTaskAction::RunNow(id) => {
                    run_command::<WsScheduledTasksRunNowRpc>(
                        commands,
                        environment,
                        endpoint,
                        ScheduledTaskDeleteInput { id },
                    )
                    .await
                }
                ScheduledTaskAction::Delete(id) => {
                    run_command::<WsScheduledTasksDeleteRpc>(
                        commands,
                        environment,
                        endpoint,
                        ScheduledTaskDeleteInput { id },
                    )
                    .await
                }
            }
        }
        .boxed_local()
    }

    pub fn archived_snapshot(
        &self,
        environment: &EnvironmentId,
    ) -> QueryLease<OrchestrationV2ArchivedShellSnapshot> {
        self.query::<WsOrchestrationV2GetArchivedShellSnapshotRpc>(
            environment,
            Empty {},
            ResourcePolicy::default(),
        )
    }

    pub(crate) fn mounted_archived_snapshot(
        &self,
        environment: &EnvironmentId,
    ) -> Option<QueryLease<OrchestrationV2ArchivedShellSnapshot>> {
        self.mounted_query(&query_identity::<
            WsOrchestrationV2GetArchivedShellSnapshotRpc,
        >(environment, &Empty {}))
    }
}

async fn run_command<M: t3_contracts::rpc::RpcMethod + 'static>(
    commands: &Services,
    environment: EnvironmentId,
    endpoint: Rc<SessionEndpoint>,
    input: M::Payload,
) -> Result<(), ClientError>
where
    M::Payload: 'static,
    M::Success: 'static,
{
    commands
        .command::<M, _>(environment, endpoint, input)?
        .await
        .map(|_| ())
        .map_err(|error| {
            Rc::try_unwrap(error).unwrap_or_else(|error| ClientError::Rejected {
                message: error.to_string(),
                detail: None,
            })
        })
}

pub fn scheduled_task_link(search: &str) -> Option<(Option<EnvironmentId>, ScheduledTaskId)> {
    let pairs = url::form_urlencoded::parse(search.trim_start_matches('?').as_bytes());
    let mut environment = None;
    let mut id = None;
    for (key, value) in pairs {
        if value.trim().is_empty() {
            continue;
        }
        match key.as_ref() {
            "taskId" => id = Some(ScheduledTaskId(value.into_owned())),
            "environmentId" => environment = Some(EnvironmentId(value.into_owned())),
            _ => {}
        }
    }
    Some((environment, id?))
}

pub fn without_scheduled_task_link(search: &str) -> String {
    let pairs = url::form_urlencoded::parse(search.trim_start_matches('?').as_bytes());
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs.filter(|(key, _)| key != "taskId"))
        .finish();
    if query.is_empty() {
        query
    } else {
        format!("?{query}")
    }
}
