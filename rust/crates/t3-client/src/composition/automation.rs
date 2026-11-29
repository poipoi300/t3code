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
        ScheduledTaskDeleteInput, ScheduledTaskListInput, ScheduledTaskListResult,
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

    pub fn can_manage_scheduled_tasks(&self, environment: &EnvironmentId) -> bool {
        self.client(environment)
            .and_then(|client| client.session())
            .and_then(|session| session.grants_scope(AuthEnvironmentScope::OrchestrationOperate))
            == Some(true)
    }

    pub fn scheduled_task_action(
        &self,
        environment: EnvironmentId,
        action: ScheduledTaskAction,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let client = self.clone();
        async move {
            let endpoint = client
                .client(&environment)
                .and_then(|client| client.session())
                .ok_or(ClientError::Disconnected)?;
            match action {
                ScheduledTaskAction::Save(input) => endpoint
                    .command::<WsScheduledTasksUpsertRpc>(*input)
                    .await
                    .map(|_| ()),
                ScheduledTaskAction::SetEnabled { id, enabled } => endpoint
                    .command::<WsScheduledTasksSetEnabledRpc>(ScheduledTaskSetEnabledInput {
                        id,
                        enabled,
                    })
                    .await
                    .map(|_| ()),
                ScheduledTaskAction::RunNow(id) => endpoint
                    .command::<WsScheduledTasksRunNowRpc>(ScheduledTaskDeleteInput { id })
                    .await
                    .map(|_| ()),
                ScheduledTaskAction::Delete(id) => endpoint
                    .command::<WsScheduledTasksDeleteRpc>(ScheduledTaskDeleteInput { id })
                    .await
                    .map(|_| ()),
            }
            .map_err(crate::rpc::RpcCallError::into_client_error)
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
