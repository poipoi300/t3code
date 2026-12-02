use super::*;
use t3_contracts::{
    auth::AuthEnvironmentScope,
    base_schemas::ScheduledTaskId,
    orchestration_v2::{
        OrchestrationV2ArchivedShellSnapshot, OrchestrationV2GetThreadTitlesInput,
        OrchestrationV2SearchThreadsInput, OrchestrationV2SearchThreadsResult,
        OrchestrationV2ThreadTitles,
    },
    rpc::{
        Empty, WsOrchestrationV2GetArchivedShellSnapshotRpc, WsOrchestrationV2GetThreadTitlesRpc,
        WsOrchestrationV2SearchThreadsRpc, WsScheduledTasksDeleteRpc,
        WsScheduledTasksGetWebhookDeliveryRpc, WsScheduledTasksListWebhookDeliveriesRpc,
        WsScheduledTasksRotateWebhookTokenRpc, WsScheduledTasksRunNowRpc,
        WsScheduledTasksSetEnabledRpc, WsScheduledTasksSubscribeRpc, WsScheduledTasksUpsertRpc,
    },
    scheduled_task::{
        ScheduledTask, ScheduledTaskDeleteInput, ScheduledTaskGetWebhookDeliveryInput,
        ScheduledTaskGetWebhookDeliveryResult, ScheduledTaskListInput, ScheduledTaskListResult,
        ScheduledTaskListWebhookDeliveriesInput, ScheduledTaskListWebhookDeliveriesResult,
        ScheduledTaskSchedule, ScheduledTaskSetEnabledInput, ScheduledTaskUpsertInput,
        ScheduledTaskWebhookDeliveryId,
    },
};

pub enum ScheduledTaskAction {
    Save(Box<ScheduledTaskUpsertInput>),
    SetEnabled { id: ScheduledTaskId, enabled: bool },
    RunNow(ScheduledTaskId),
    Delete(ScheduledTaskId),
    RotateWebhook(ScheduledTaskId),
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
        self.client(environment)?
            .live_store_endpoint()
            .map(|(generation, _)| generation)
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
        let rotate = matches!(action, ScheduledTaskAction::RotateWebhook(_));
        let identity = move |task: &ScheduledTask| {
            (
                task.id.clone(),
                task.created_at.clone(),
                task.project_id.clone(),
                task.schedule.clone(),
                task.title.clone(),
                task.prompt.clone(),
                if rotate {
                    task.webhook.clone().flatten()
                } else {
                    None
                },
            )
        };
        let id = task.id.clone();
        let target = match &action {
            ScheduledTaskAction::RunNow(target) | ScheduledTaskAction::Delete(target) => {
                Some(target)
            }
            ScheduledTaskAction::RotateWebhook(target)
                if matches!(task.schedule, ScheduledTaskSchedule::Webhook(_))
                    && task.webhook.as_ref().is_some_and(Option::is_some) =>
            {
                Some(target)
            }
            _ => None,
        };
        let binding = if target == Some(&id) {
            self.bind_action(&environment, identity(task))
        } else {
            Err(ClientError::InvalidPayload(
                "scheduled task confirmation target".into(),
            ))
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
        let binding = self.bind_action(&environment, ());
        let client = self.clone();
        async move {
            let binding = binding?;
            let endpoint = Rc::new(binding.endpoint(&client, Some(&()))?);
            let commands = &client.inner.commands;
            commands.ensure_session(&environment, binding.generation());
            let result = match action {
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
                ScheduledTaskAction::RotateWebhook(id) => {
                    run_command::<WsScheduledTasksRotateWebhookTokenRpc>(
                        commands,
                        environment,
                        endpoint,
                        ScheduledTaskDeleteInput { id },
                    )
                    .await
                }
            };
            if result.is_err() && !matches!(result, Err(ClientError::DeliveryUnknown)) {
                binding.check(&client, Some(&()))?;
            }
            result
        }
        .boxed_local()
    }

    /// Only resolves the URL of a webhook in the currently connected task stream.
    pub fn scheduled_task_webhook_address(
        &self,
        environment: &EnvironmentId,
        id: &ScheduledTaskId,
    ) -> Option<(Option<String>, Option<&'static str>)> {
        if !self.can_manage_scheduled_tasks(environment) {
            return None;
        }
        let live = self.live_scheduled_tasks(environment)?;
        let task = live.tasks.iter().find(|task| &task.id == id)?;
        let endpoint = task.webhook.as_ref()?.as_ref()?;
        if let Some(url) = &endpoint.url {
            return Some((Some(url.0.clone()), None));
        }
        let url = self
            .client(environment)
            .and_then(|client| client.http_base_url())
            .and_then(|base| url::Url::parse(&base).ok())
            .and_then(|base| base.join(&endpoint.path.0).ok());
        let Some(url) = url else {
            return Some((
                None,
                Some("Link this environment to T3 Connect for a public URL."),
            ));
        };
        let note = if crate::thread_views::link_request::is_loopback_url(url.as_str()) {
            "Only this computer can call this address. Link T3 Connect for a public URL."
        } else {
            "Works wherever this environment's address is reachable. Link T3 Connect for a public URL."
        };
        Some((Some(url.into()), Some(note)))
    }

    pub fn copy_scheduled_task_webhook_url(
        &self,
        url: String,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let platform = self.inner.platform.clone();
        async move {
            platform
                .clipboard_write(vec![crate::platform::MimeData {
                    mime: "text/plain".into(),
                    bytes: url.into_bytes(),
                }])
                .await?;
            Ok(())
        }
        .boxed_local()
    }

    pub fn webhook_delivery_mode(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Option<bool>> {
        let environment = environment.clone();
        let runtime = self.clone();
        async move {
            if runtime.settings().primary_environment().as_ref() != Some(&environment) {
                return None;
            }
            let client = runtime.client(&environment)?;
            let (generation, session) = client.live_store_endpoint()?;
            if session.grants_scope(AuthEnvironmentScope::RelayRead) != Some(true) {
                return None;
            }
            let http = client.pull_request_http()?;
            let state = http
                .execute::<t3_contracts::environment_http::EnvironmentCloudLinkStateResult>(
                    "GET",
                    "/api/connect/link-state",
                    None,
                    8_000,
                )
                .await
                .ok()?
                .into_inner();
            (runtime.automation_session(&environment) == Some(generation)
                && runtime.settings().primary_environment().as_ref() == Some(&environment))
            .then(|| {
                state
                    .hold_webhooks_while_offline
                    .flatten()
                    .unwrap_or_default()
            })
        }
        .boxed_local()
    }

    pub fn scheduled_task_deliveries(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
    ) -> QueryLease<ScheduledTaskListWebhookDeliveriesResult> {
        self.query::<WsScheduledTasksListWebhookDeliveriesRpc>(
            environment,
            ScheduledTaskListWebhookDeliveriesInput {
                id,
                accept_any_outcome: Some(Some(true)),
            },
            ResourcePolicy::default(),
        )
    }

    pub fn scheduled_task_delivery(
        &self,
        environment: &EnvironmentId,
        id: ScheduledTaskId,
        delivery_id: ScheduledTaskWebhookDeliveryId,
    ) -> QueryLease<ScheduledTaskGetWebhookDeliveryResult> {
        self.query::<WsScheduledTasksGetWebhookDeliveryRpc>(
            environment,
            ScheduledTaskGetWebhookDeliveryInput {
                id,
                delivery_id,
                accept_any_outcome: Some(Some(true)),
            },
            ResourcePolicy::default(),
        )
    }

    pub fn scheduled_task_thread_search(
        &self,
        environment: &EnvironmentId,
        input: OrchestrationV2SearchThreadsInput,
        shell_generation: u64,
    ) -> QueryLease<OrchestrationV2SearchThreadsResult> {
        self.query_scoped::<WsOrchestrationV2SearchThreadsRpc>(
            environment,
            input,
            ResourcePolicy::default(),
            Some(&format!("scheduled-task-destinations:{shell_generation}")),
        )
    }

    pub fn scheduled_task_thread_title(
        &self,
        key: &ThreadKey,
    ) -> QueryLease<OrchestrationV2ThreadTitles> {
        self.query::<WsOrchestrationV2GetThreadTitlesRpc>(
            &key.environment,
            OrchestrationV2GetThreadTitlesInput {
                thread_ids: vec![key.thread.clone()],
            },
            ResourcePolicy::default(),
        )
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    use crate::testing::environment::{EnvironmentPlatform, FakeEnvironment};
    use futures::{executor::LocalPool, task::LocalSpawnExt};

    fn webhook_fixture() -> (
        LocalPool,
        ClientRuntime<EnvironmentPlatform>,
        FakeEnvironment,
        EnvironmentId,
    ) {
        let mut pool = LocalPool::new();
        let executor = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| executor.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("one", spawn.clone());
        server.set_permissions(&["orchestration:read", "relay:read"]);
        server.set_hold_webhooks_while_offline(true);
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool.run_until(client.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        (pool, client, server, environment)
    }

    #[test]
    fn webhook_delivery_mode_does_not_request_link_state_on_a_non_primary_environment() {
        let (mut pool, client, server, environment) = webhook_fixture();
        let release = server.defer_link_state();
        let mut read = client.webhook_delivery_mode(&environment);
        assert_eq!(read.as_mut().now_or_never(), Some(None));
        client.supply_test_primary_route(&environment);
        let mut read = client.webhook_delivery_mode(&environment);
        assert_eq!(
            read.as_mut().now_or_never(),
            None,
            "only the primary asks for link state"
        );
        release.send(()).unwrap();
        assert_eq!(pool.run_until(read), Some(true));
    }

    #[test]
    fn webhook_delivery_mode_requires_relay_read_even_on_the_primary() {
        let (mut pool, client, server, environment) = webhook_fixture();
        server.set_permissions(&["orchestration:read"]);
        pool.run_until(client.reconnect(&environment)).unwrap();
        pool.run_until_stalled();
        client.supply_test_primary_route(&environment);
        let release = server.defer_link_state();
        let mut read = client.webhook_delivery_mode(&environment);
        assert_eq!(read.as_mut().now_or_never(), Some(None));
        drop(release);
    }

    #[test]
    fn webhook_delivery_mode_discards_a_reply_after_the_primary_changes() {
        let (mut pool, client, server, environment) = webhook_fixture();
        client.supply_test_primary_route(&environment);
        let generation = client.automation_session(&environment).unwrap();
        let release = server.defer_link_state();
        let mut read = client.webhook_delivery_mode(&environment);
        assert_eq!(read.as_mut().now_or_never(), None);
        client.inner.environments.borrow_mut()[0]
            .routes
            .retain(|route| route.mode != crate::connection::ConnectionMode::Local);
        assert_eq!(client.automation_session(&environment), Some(generation));
        release.send(()).unwrap();
        assert_eq!(pool.run_until(read), None);
    }

    #[test]
    fn webhook_delivery_mode_discards_a_reply_after_the_session_changes() {
        let (mut pool, client, server, environment) = webhook_fixture();
        client.supply_test_primary_route(&environment);
        let release = server.defer_link_state();
        let mut read = client.webhook_delivery_mode(&environment);
        assert_eq!(read.as_mut().now_or_never(), None);
        // Advance the store independently of the HTTP authorization so only the generation
        // check can reject the successful response.
        client.store().begin_session(environment.clone());
        assert_eq!(client.automation_session(&environment), None);
        assert_eq!(
            client.settings().primary_environment().as_ref(),
            Some(&environment)
        );
        release.send(()).unwrap();
        assert_eq!(pool.run_until(read), None);
    }

    #[test]
    fn scheduled_task_send_failure_checks_the_session_when_no_frame_was_written() {
        use t3_rpc::CallKind;

        let mut pool = LocalPool::new();
        let executor = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| executor.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("one", spawn.clone());
        server.register("scheduledTasks.setEnabled", CallKind::Unary);
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool.run_until(client.pair(server.pairing())).unwrap();
        pool.run_until_stalled();

        server.disconnect_sockets();
        let mut write = client.scheduled_task_action(
            environment,
            ScheduledTaskAction::SetEnabled {
                id: ScheduledTaskId("daily".into()),
                enabled: false,
            },
        );
        assert!(
            write.as_mut().now_or_never().is_none(),
            "RPC entered the session queue"
        );
        let outcome = pool.run_until(write);
        assert!(server.calls("scheduledTasks.setEnabled").is_empty());
        assert!(
            matches!(outcome, Err(ClientError::SessionChanged)),
            "{outcome:?}"
        );
    }
}
