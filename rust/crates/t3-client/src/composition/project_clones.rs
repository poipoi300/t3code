use super::*;
use crate::{
    rpc::RpcCallError,
    services::sessions::{SessionBoundAction, follow_resource},
    workspace::ProjectKey,
};
use t3_contracts::{
    project_clone::{ProjectCloneActionInput, ProjectCloneListEvent, ProjectCloneSubscribeInput},
    rpc::{
        WsProjectCloneCancelRpc, WsProjectCloneRetryRpc, WsProjectsMutateRpc,
        WsSubscribeProjectClonesRpc,
    },
};

pub(crate) fn project_write_error<E: serde::Serialize>(error: RpcCallError<E>) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Rejected(_) => error.into_client_error(),
        _ => ClientError::DeliveryUnknown,
    }
}

#[derive(Clone, Copy)]
pub enum CloneAction {
    Cancel,
    Retry,
    Remove,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn machine_clone(
        &self,
        project: ProjectKey,
    ) -> Result<crate::navigation::add_project_to_machine::MachineClone<P>, ClientError> {
        crate::navigation::add_project_to_machine::MachineClone::new(
            self.clone(),
            self.inner.platform.clone(),
            project,
        )
    }

    pub fn project_clones(&self, environment: &EnvironmentId) -> QueryLease<ProjectCloneListEvent> {
        self.share_query::<WsSubscribeProjectClonesRpc>(
            environment,
            &ProjectCloneSubscribeInput {},
            ResourcePolicy::default(),
            |resource| {
                let sessions = self
                    .query_connections(environment)
                    .map(|connection| connection.session)
                    .boxed_local();
                let host = self.inner.platform.clone();
                let target = environment.clone();
                async move {
                    let _ = follow_resource::<WsSubscribeProjectClonesRpc, _, _>(
                        &resource,
                        &host,
                        target,
                        sessions,
                        ProjectCloneSubscribeInput {},
                        |_| false,
                    )
                    .await;
                    resource.close();
                }
                .boxed_local()
            },
        )
    }

    pub fn watch_project_clones(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxStream<'static, Rc<ProjectCloneListEvent>> {
        let lease = self.project_clones(environment);
        let observed = lease.resource().observe(self.inner.platform.monotonic_ms());
        let runtime = self.clone();
        let environment = environment.clone();
        observed
            .filter_map(move |_| {
                let generation = runtime
                    .client(&environment)
                    .and_then(|client| client.live_store_endpoint())
                    .map(|(generation, _)| generation);
                futures::future::ready(lease.resource().snapshot_for_session(generation).value)
            })
            .boxed_local()
    }

    pub async fn project_clone_action(
        &self,
        binding: &SessionBoundAction<ProjectKey>,
        key: &ProjectKey,
        action: CloneAction,
    ) -> Result<(), ClientError> {
        let endpoint = binding.endpoint(self, Some(key))?;
        let input = ProjectCloneActionInput {
            project_id: key.project.clone(),
        };
        match action {
            CloneAction::Cancel => {
                endpoint
                    .command::<WsProjectCloneCancelRpc>(input)
                    .await
                    .map_err(project_write_error)?;
            }
            CloneAction::Retry => {
                endpoint
                    .command::<WsProjectCloneRetryRpc>(input)
                    .await
                    .map_err(project_write_error)?;
            }
            CloneAction::Remove => {
                let command = crate::operations::allocate_command_id(&self.inner.platform, None)?;
                let input = serde_json::from_value(serde_json::json!({
                    "type": "project.delete", "commandId": command, "projectId": key.project,
                }))?;
                endpoint
                    .command::<WsProjectsMutateRpc>(input)
                    .await
                    .map_err(project_write_error)?;
            }
        }
        Ok(())
    }

    pub fn draft_project_key(&self, draft_id: &str) -> Option<ProjectKey> {
        let document = self.composer_drafts().document();
        let doc = document.borrow();
        let draft = &doc["draftThreadsByThreadKey"][draft_id];
        Some(ProjectKey {
            environment: EnvironmentId(draft["environmentId"].as_str()?.into()),
            project: draft["projectId"].as_str()?.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::environment::{EnvironmentPlatform, FakeEnvironment};
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use t3_rpc::CallKind;

    fn fixture() -> (
        LocalPool,
        FakeEnvironment,
        ClientRuntime<EnvironmentPlatform>,
        EnvironmentId,
    ) {
        let mut pool = LocalPool::new();
        let executor = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |future| executor.spawn_local(future).expect("fixture task"));
        let server = FakeEnvironment::at_origin("target", "https://localhost", spawn.clone());
        server.set_permissions(&["orchestration:read", "source-control:write"]);
        server.register("subscribeProjectClones", CallKind::Stream);
        server.register("projectClone.cancel", CallKind::Unary);
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let environment = pool
            .run_until(client.pair(server.pairing()))
            .expect("pair localhost fake");
        pool.run_until_stalled();
        (pool, server, client, environment)
    }

    fn snapshot(phase: &str) -> serde_json::Value {
        json!([{
            "projectId":"project","remoteUrl":"https://localhost/team/project.git",
            "destinationPath":"/projects/project","repository":null,"phase":phase,
            "stage":"receiving","percent":50,"detail":"1 MiB/s","error":null,
            "startedAt":"2026-01-01T00:00:00.000Z","endedAt":null,"sequence":1
        }])
    }

    #[test]
    fn clone_lease_shares_the_stream_and_keeps_the_authoritative_value_on_disconnect() {
        let (mut pool, server, client, environment) = fixture();
        let frames = server.stream_updates("subscribeProjectClones");
        let mut notices = client.watch_project_clones(&environment);
        let lease = client.project_clones(&environment);
        pool.run_until_stalled();
        assert_eq!(server.calls("subscribeProjectClones"), vec![json!({})]);
        frames
            .unbounded_send(snapshot("running"))
            .expect("active stream");
        let list = pool.run_until(notices.next()).expect("running frame");
        assert_eq!(list[0].percent, Some(50));
        assert_eq!(
            lease.resource().snapshot().value.as_deref(),
            Some(list.as_ref())
        );
        server.disconnect_sockets();
        pool.run_until_stalled();
        assert!(frames.is_closed());
        assert_eq!(
            lease.resource().snapshot().value.as_deref(),
            Some(list.as_ref())
        );
        assert!(
            notices.next().now_or_never().is_none(),
            "a disconnect is not an empty list"
        );
    }

    #[test]
    fn clone_mutations_report_unknown_without_a_typed_rejection_or_not_sent_evidence() {
        for error in [
            RpcCallError::<serde_json::Value>::Unknown,
            RpcCallError::Interrupted,
            RpcCallError::InvalidResponse,
            RpcCallError::Defect,
            RpcCallError::Overflow,
        ] {
            assert!(matches!(
                project_write_error(error),
                ClientError::DeliveryUnknown
            ));
        }
    }

    #[test]
    fn project_write_error_distinguishes_not_sent_from_a_typed_rejection() {
        assert!(matches!(
            project_write_error(RpcCallError::<serde_json::Value>::NotSent(
                ClientError::Disconnected
            )),
            ClientError::SessionChanged
        ));
        assert_eq!(
            project_write_error(RpcCallError::Rejected(vec![
                serde_json::json!({"message":"Destination is not empty."})
            ]))
            .to_string(),
            "Destination is not empty."
        );
    }

    #[test]
    fn clone_action_refuses_stale_session_and_keeps_sent_result_unknown() {
        for sent in [false, true] {
            let (mut pool, server, client, environment) = fixture();
            let key = ProjectKey {
                environment: environment.clone(),
                project: "project".into(),
            };
            let binding = client
                .bind_action(&environment, key.clone())
                .expect("live session");
            let _reply = server.defer_reply("projectClone.cancel");
            let operation = client.project_clone_action(&binding, &key, CloneAction::Cancel);
            let mut operation = Box::pin(operation);
            if sent {
                assert!(operation.as_mut().now_or_never().is_none());
                pool.run_until_stalled();
            }
            assert_eq!(server.calls("projectClone.cancel").len(), usize::from(sent));
            server.disconnect_sockets();
            pool.run_until_stalled();
            let result = pool.run_until(operation);
            if sent {
                assert!(
                    matches!(result, Err(ClientError::DeliveryUnknown)),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(result, Err(ClientError::SessionChanged)),
                    "{result:?}"
                );
            }
            assert_eq!(server.calls("projectClone.cancel").len(), usize::from(sent));
        }
    }
}
