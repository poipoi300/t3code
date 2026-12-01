//! Welcome's project scan and session-bound import.
use super::FirstRun;
use crate::{
    ClientError,
    composition::{ClientRuntime, QueryLease},
    operations::allocate_command_id,
    platform::{
        Platform, StorageArea, StorageCondition, StorageKey, StorageTransaction, StorageWrite,
    },
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::{resources::ResourcePolicy, sessions::SessionBoundAction},
    store::StoreSnapshot,
    types::{EnvironmentId, ProjectId, QueryState},
    view_logic::onboarding::{
        ImportProject, ImportSelection, onboarding_project_key, recent_onboarding_projects,
        resolve_onboarding_project_id,
    },
    workspace::{ProjectKey, projects::normalize_project_path_for_comparison},
};
use futures::{StreamExt, future::Either, stream::LocalBoxStream};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, rc::Rc};
use t3_contracts::{
    agent_sessions::{
        AgentSessionImportInput, AgentSessionImportResult, AgentSessionProjectCandidate,
        AgentSessionScanInput, AgentSessionScanResult,
    },
    auth::AuthEnvironmentScope::OrchestrationOperate,
    project::{ProjectMutation, ProjectMutationMember1, ProjectMutationMember1Type},
    rpc::{WsAgentSessionsImportRpc, WsAgentSessionsScanRpc, WsProjectsMutateRpc},
};

type ScanState = QueryState<Rc<AgentSessionScanResult>>;

#[derive(Clone)]
pub struct ProjectScans<P: Platform + Clone + 'static> {
    first_run: FirstRun<P>,
    environment: EnvironmentId,
    lease: QueryLease<AgentSessionScanResult>,
}

pub struct OnboardingImport<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    environment: EnvironmentId,
    binding: SessionBoundAction<EnvironmentId>,
    candidates: Vec<AgentSessionProjectCandidate>,
}

#[derive(Default)]
pub struct ImportSummary {
    pub landing: Option<ProjectKey>,
    pub imported_count: u64,
    pub skipped_count: u64,
    pub failed_projects: usize,
}

#[derive(Deserialize, Serialize)]
enum Attempt {
    Pending,
    Created(ProjectId),
    Complete(ProjectId, AgentSessionImportResult),
}

impl<P: Platform + Clone + 'static> FirstRun<P> {
    pub fn project_scans(&self, environment: EnvironmentId) -> ProjectScans<P> {
        ProjectScans {
            lease: self.0.query::<WsAgentSessionsScanRpc>(
                &environment,
                AgentSessionScanInput {},
                ResourcePolicy::default(),
            ),
            first_run: self.clone(),
            environment,
        }
    }

    pub async fn open_imported_project(&self, key: ProjectKey) -> Result<String, ClientError> {
        let binding = self.0.bind_action(&key.environment, key.clone())?;
        let mut changes = self.0.store().subscribe_environment(&key.environment);
        let timeout = self.0.inner.platform.sleep(10_000);
        futures::pin_mut!(timeout);
        let threads = self.0.new_threads();
        loop {
            binding.check(&self.0, Some(&key))?;
            if import_projects(&self.0.store().snapshot(), &key.environment)
                .iter()
                .any(|project| project.id == &key.project)
            {
                return threads.open_project(key, None, None).await;
            }
            match futures::future::select(changes.next(), timeout.as_mut()).await {
                Either::Left((Some(_), _)) => {}
                _ => return Err(ClientError::Cancelled),
            }
        }
    }
}

impl<P: Platform + Clone + 'static> ProjectScans<P> {
    pub fn snapshot(&self) -> ScanState {
        self.lease.resource().snapshot()
    }

    pub fn watch(&self) -> LocalBoxStream<'static, ScanState> {
        let lease = self.lease.clone();
        self.lease
            .resource()
            .observe(self.first_run.0.inner.platform.monotonic_ms())
            .map(move |_| lease.resource().snapshot())
            .boxed_local()
    }

    pub fn refresh(&self) {
        self.lease.resource().invalidate();
    }

    pub fn can_import(&self) -> bool {
        self.first_run
            .endpoint(&self.environment)
            .ok()
            .and_then(|endpoint| endpoint.grants_scope(OrchestrationOperate))
            == Some(true)
    }

    pub fn new_project_filter(&self) -> impl Fn(&AgentSessionProjectCandidate) -> bool + use<P> {
        let snapshot = self.first_run.0.store().snapshot();
        let is_new = crate::view_logic::onboarding::new_onboarding_project_filter(
            &import_projects(&snapshot, &self.environment),
        );
        let environment = self.environment.clone();
        move |candidate| is_new(&environment, candidate)
    }

    pub fn recent<'a>(
        &self,
        candidates: &'a [AgentSessionProjectCandidate],
    ) -> Vec<&'a AgentSessionProjectCandidate> {
        let now = self.first_run.0.inner.platform.now_epoch_ms() as i64;
        let is_new = self.new_project_filter();
        recent_onboarding_projects(candidates, now)
            .into_iter()
            .filter(|candidate| is_new(candidate))
            .collect()
    }

    pub fn selected<'a>(
        &self,
        candidates: &'a [AgentSessionProjectCandidate],
        selection: &ImportSelection,
    ) -> Vec<&'a AgentSessionProjectCandidate> {
        selection.selected(&self.environment, candidates, self.recent(candidates))
    }

    fn selection_key(&self) -> StorageKey {
        StorageKey::new(
            "welcome-import-selection",
            Some(self.environment.clone()),
            "selection",
        )
    }

    pub async fn load_selection(&self) -> Result<ImportSelection, ClientError> {
        let value = self
            .first_run
            .0
            .inner
            .platform
            .get(StorageArea::Ordinary, self.selection_key())
            .await?;
        Ok(value
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
            .unwrap_or_default())
    }

    pub async fn save_selection(
        &self,
        selection: Option<&ImportSelection>,
    ) -> Result<(), ClientError> {
        let value = selection.map(serde_json::to_vec).transpose()?;
        self.first_run
            .0
            .inner
            .platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: self.selection_key(),
                    value,
                }],
            )
            .await?;
        Ok(())
    }

    /// Accept only the scan that supplied the visible selection and belongs to this session.
    pub fn bind(
        &self,
        scan: &Rc<AgentSessionScanResult>,
        selected_keys: &BTreeSet<String>,
    ) -> Result<OnboardingImport<P>, ClientError> {
        let runtime = &self.first_run.0;
        let binding = runtime
            .bind_action(&self.environment, self.environment.clone())
            .map_err(|_| ClientError::SessionChanged)?;
        let live = self
            .lease
            .resource()
            .snapshot_for_session(Some(binding.generation()));
        if !live.value.is_some_and(|value| Rc::ptr_eq(&value, scan)) {
            return Err(ClientError::SessionChanged);
        }
        let candidates = scan
            .candidates
            .iter()
            .filter(|candidate| {
                selected_keys.contains(&onboarding_project_key(
                    &self.environment,
                    &candidate.path.0,
                ))
            })
            .cloned()
            .collect();
        Ok(OnboardingImport {
            runtime: runtime.clone(),
            environment: self.environment.clone(),
            binding,
            candidates,
        })
    }
}

impl<P: Platform + Clone + 'static> OnboardingImport<P> {
    pub async fn run(self, summary: &mut ImportSummary) -> Result<(), ClientError> {
        let mut landed_on_history = false;
        for candidate in &self.candidates {
            match self.import_project(candidate).await {
                Ok((project, result)) => {
                    let key = ProjectKey {
                        environment: self.environment.clone(),
                        project,
                    };
                    if result.imported_count > 0 && !landed_on_history {
                        landed_on_history = true;
                        summary.landing = Some(key);
                    } else if summary.landing.is_none() && result.skipped_count == 0 {
                        summary.landing = Some(key);
                    }
                    summary.imported_count += result.imported_count;
                    summary.skipped_count += result.skipped_count;
                }
                Err(ClientError::Rejected { .. }) => summary.failed_projects += 1,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn endpoint(&self) -> Result<SessionEndpoint, ClientError> {
        let endpoint = self
            .binding
            .endpoint(&self.runtime, Some(&self.environment))?;
        if endpoint.grants_scope(OrchestrationOperate) != Some(true) {
            return Err(ClientError::SessionChanged);
        }
        Ok(endpoint)
    }

    async fn import_project(
        &self,
        candidate: &AgentSessionProjectCandidate,
    ) -> Result<(ProjectId, AgentSessionImportResult), ClientError> {
        self.endpoint()?;
        let key = StorageKey::new(
            "welcome-import-attempt",
            Some(self.environment.clone()),
            normalize_project_path_for_comparison(&candidate.path.0),
        );
        let platform = &self.runtime.inner.platform;
        let previous = platform.get(StorageArea::Ordinary, key.clone()).await?;
        let mut created = match previous
            .as_deref()
            .map(serde_json::from_slice)
            .transpose()?
        {
            Some(Attempt::Complete(id, result)) => return Ok((id, result)),
            Some(Attempt::Pending) => return Err(ClientError::DeliveryUnknown),
            Some(Attempt::Created(id)) => Some(id),
            None => None,
        };
        let pending = serde_json::to_vec(&Attempt::Pending)?;
        // Claim before either mutation. A crash or a missing reply leaves the claim in place,
        // so reopening Welcome or racing another window cannot send the project again.
        if !platform
            .transaction(StorageTransaction {
                conditions: vec![StorageCondition {
                    area: StorageArea::Ordinary,
                    key: key.clone(),
                    expected: previous,
                }],
                ordinary: vec![StorageWrite {
                    key: key.clone(),
                    value: Some(pending),
                }],
                ..Default::default()
            })
            .await?
        {
            return Err(ClientError::DeliveryUnknown);
        }

        let result = self.send_project(candidate, &mut created).await;
        let value = match &result {
            Ok((id, result)) => Some(serde_json::to_vec(&Attempt::Complete(
                id.clone(),
                result.clone(),
            ))?),
            Err(ClientError::DeliveryUnknown) => return result,
            Err(_) => created
                .map(|id| serde_json::to_vec(&Attempt::Created(id)))
                .transpose()?,
        };
        // The request's outcome is already known. If updating the claim fails, it
        // stays pending and still prevents a second write.
        let _ = platform
            .write(StorageArea::Ordinary, vec![StorageWrite { key, value }])
            .await;
        result
    }

    async fn send_project(
        &self,
        candidate: &AgentSessionProjectCandidate,
        created: &mut Option<ProjectId>,
    ) -> Result<(ProjectId, AgentSessionImportResult), ClientError> {
        let endpoint = self.endpoint()?;
        let project_id = match existing_project(&self.runtime, &self.environment, candidate)
            .or_else(|| created.clone())
        {
            Some(id) => id,
            None => {
                let id = ProjectId(allocate_command_id(&self.runtime.inner.platform, None)?.0);
                endpoint
                    .command::<WsProjectsMutateRpc>(ProjectMutation::Create(
                        ProjectMutationMember1 {
                            r#type: ProjectMutationMember1Type::ProjectCreate,
                            command_id: t3_contracts::base_schemas::CommandId(format!(
                                "onboarding:project:create:{}",
                                id.0
                            )),
                            project_id: id.clone(),
                            title: candidate.title.clone(),
                            workspace_root: candidate.path.clone(),
                            create_workspace_root_if_missing: Some(Some(false)),
                            default_model_selection: Some(None),
                            scripts: None,
                        },
                    ))
                    .await
                    .map_err(import_error)?;
                *created = Some(id.clone());
                id
            }
        };
        let result = self
            .endpoint()?
            .command::<WsAgentSessionsImportRpc>(AgentSessionImportInput {
                project_id: project_id.clone(),
                expected_workspace_root: Some(Some(candidate.path.clone())),
            })
            .await
            .map_err(import_error)?;
        Ok((project_id, result))
    }
}

fn import_error(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::NotSent(_) => ClientError::SessionChanged,
        RpcCallError::Rejected(_) => error.into_client_error(),
        // A reply that cannot be decoded or otherwise confirmed is also unsafe to retry.
        _ => ClientError::DeliveryUnknown,
    }
}

fn import_projects<'a>(
    snapshot: &'a StoreSnapshot,
    environment: &'a EnvironmentId,
) -> Vec<ImportProject<'a>> {
    snapshot
        .environments
        .get(environment)
        .and_then(|state| state.shell.snapshot.as_ref())
        .into_iter()
        .flat_map(|shell| &shell.projects)
        .filter(|project| project.archived_at.as_ref().is_none_or(Option::is_none))
        .map(|project| ImportProject {
            id: &project.id,
            environment,
            workspace_root: &project.workspace_root.0,
        })
        .collect()
}

fn existing_project<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    environment: &EnvironmentId,
    candidate: &AgentSessionProjectCandidate,
) -> Option<ProjectId> {
    let snapshot = runtime.store().snapshot();
    resolve_onboarding_project_id(
        &import_projects(&snapshot, environment),
        environment,
        candidate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ClientStore,
        composition::Spawner,
        testing::{
            CallKind,
            environment::{EnvironmentPlatform, FakeEnvironment, shell},
        },
    };
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    use serde_json::json;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    const SCAN: &str = "agentSessions.scan";
    const IMPORT: &str = "agentSessions.import";
    const CREATE: &str = "projects.mutate";

    struct Fixture {
        pool: LocalPool,
        client: ClientRuntime<EnvironmentPlatform>,
        server: FakeEnvironment,
        environment: EnvironmentId,
    }

    impl Fixture {
        fn new(existing: bool) -> Self {
            let mut pool = LocalPool::new();
            let spawner = pool.spawner();
            let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("spawn"));
            let server = FakeEnvironment::new("import-test", spawn.clone());
            for method in [SCAN, IMPORT, CREATE] {
                server.register(method, CallKind::Unary);
            }
            server.reply(SCAN, Ok(Self::scan(existing)));
            let client = ClientRuntime::new(
                server.platform(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn,
            );
            let environment = pool.run_until(client.pair(server.pairing())).expect("pair");
            pool.run_until_stalled();
            Self {
                pool,
                client,
                server,
                environment,
            }
        }

        fn scan(existing: bool) -> serde_json::Value {
            let mut candidate = json!({
                "title": "A scanned project", "path": "/existing/source",
                "sources": ["codex"], "threadCount": 2, "lastActiveAt": null,
                "alreadyImported": false
            });
            if existing {
                candidate["projectId"] = json!("saved-project");
            }
            json!({"scannedAt": "2026-12-01T00:00:00.000Z", "candidates": [candidate]})
        }

        fn scans(&mut self) -> ProjectScans<EnvironmentPlatform> {
            let scans = self
                .client
                .first_run()
                .project_scans(self.environment.clone());
            self.pool.run_until_stalled();
            scans
        }

        fn plan(&mut self) -> OnboardingImport<EnvironmentPlatform> {
            let scans = self.scans();
            let scan = scans.snapshot().value.expect("scan");
            scans.bind(&scan, &self.keys()).expect("bind")
        }

        fn keys(&self) -> BTreeSet<String> {
            BTreeSet::from([onboarding_project_key(
                &self.environment,
                "/existing/source",
            )])
        }
    }

    #[test]
    fn creates_only_the_selected_directory_and_imports_with_the_created_id_and_expected_root() {
        let mut f = Fixture::new(false);
        let plan = f.plan();
        let mut project = shell(&[])["projects"][0].clone();
        project["deletedAt"] = json!(null);
        f.server.reply(CREATE, Ok(project));
        f.server
            .reply(IMPORT, Ok(json!({"importedCount":2,"skippedCount":0})));
        let mut summary = ImportSummary::default();
        f.pool.run_until(plan.run(&mut summary)).expect("import");
        let create = f.server.calls(CREATE);
        assert_eq!(create.len(), 1);
        assert_eq!(create[0]["title"], "A scanned project");
        assert_eq!(create[0]["workspaceRoot"], "/existing/source");
        assert_eq!(create[0]["createWorkspaceRootIfMissing"], false);
        let import = f.server.calls(IMPORT);
        assert_eq!(import.len(), 1);
        assert_eq!(import[0]["projectId"], create[0]["projectId"]);
        assert_eq!(import[0]["expectedWorkspaceRoot"], "/existing/source");
        assert_eq!(summary.imported_count, 2);
        assert_eq!(summary.landing.expect("landing").environment, f.environment);
    }

    #[test]
    fn refuses_an_import_bound_to_a_replaced_session_even_after_the_same_scan_returns() {
        let mut f = Fixture::new(true);
        let scans = f.scans();
        let scan = scans.snapshot().value.expect("scan");
        let plan = scans.bind(&scan, &f.keys()).expect("bind");
        f.server.reply(SCAN, Ok(Fixture::scan(true)));
        f.pool
            .run_until(f.client.reconnect(&f.environment))
            .expect("reconnect");
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(SCAN).len(), 2);
        assert!(matches!(
            f.pool.run_until(plan.run(&mut ImportSummary::default())),
            Err(ClientError::SessionChanged)
        ));
        assert!(f.server.calls(IMPORT).is_empty());
    }

    #[test]
    fn a_cached_scan_cannot_supply_choices_to_a_new_session_before_the_new_scan_answers() {
        let mut f = Fixture::new(true);
        let scans = f.scans();
        let cached = scans.snapshot().value.expect("scan");
        let _reply = f.server.defer_reply(SCAN);
        f.pool
            .run_until(f.client.reconnect(&f.environment))
            .expect("reconnect");
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(SCAN).len(), 2);
        assert!(scans.can_import());
        assert!(matches!(
            scans.bind(&cached, &f.keys()),
            Err(ClientError::SessionChanged)
        ));
    }

    #[test]
    fn an_unsent_import_reports_session_changed() {
        assert!(matches!(
            import_error(RpcCallError::NotSent(ClientError::Disconnected)),
            ClientError::SessionChanged
        ));
    }

    #[test]
    fn a_lost_reply_cannot_resend_from_a_fresh_welcome_page() {
        let mut f = Fixture::new(true);
        let plan = f.plan();
        let _reply = f.server.defer_reply(IMPORT);
        let (tx, rx) = futures::channel::oneshot::channel();
        f.pool
            .spawner()
            .spawn_local(async move {
                let _ = tx.send(plan.run(&mut ImportSummary::default()).await);
            })
            .expect("run");
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(IMPORT).len(), 1, "the server saw the import");
        f.server.disconnect_sockets();
        assert!(matches!(
            f.pool.run_until(rx).expect("result"),
            Err(ClientError::DeliveryUnknown)
        ));
        f.server.reply(SCAN, Ok(Fixture::scan(true)));
        f.pool
            .run_until(f.client.reconnect(&f.environment))
            .expect("reconnect");
        f.pool.run_until_stalled();
        let next = f.plan();
        assert!(matches!(
            f.pool.run_until(next.run(&mut ImportSummary::default())),
            Err(ClientError::DeliveryUnknown)
        ));
        assert_eq!(f.server.calls(IMPORT).len(), 1);
    }
}
