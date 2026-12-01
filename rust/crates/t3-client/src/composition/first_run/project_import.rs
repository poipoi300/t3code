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
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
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
    attempts: Rc<RefCell<BTreeMap<String, Attempt>>>,
}

pub struct OnboardingImport<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
    environment: EnvironmentId,
    binding: SessionBoundAction<EnvironmentId>,
    candidates: Vec<AgentSessionProjectCandidate>,
    attempts: Rc<RefCell<BTreeMap<String, Attempt>>>,
}

#[derive(Default)]
pub struct ImportSummary {
    pub landing: Option<ProjectKey>,
    pub imported_count: u64,
    pub skipped_count: u64,
    pub failed_projects: usize,
}

#[derive(Clone, Deserialize, Serialize)]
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
            attempts: Default::default(),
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
            .last_value_for_session(binding.generation());
        if !live.is_some_and(|value| Rc::ptr_eq(&value, scan)) {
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
            attempts: self.attempts.clone(),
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
        let path = normalize_project_path_for_comparison(&candidate.path.0);
        let key = StorageKey::new(
            "welcome-import-attempt",
            Some(self.environment.clone()),
            path.clone(),
        );
        let platform = &self.runtime.inner.platform;
        let previous = platform.get(StorageArea::Ordinary, key.clone()).await?;
        // Only uncertain delivery survives a Welcome page. Older versions also persisted
        // confirmed outcomes, which can now be replaced by this page's claim.
        if matches!(
            previous
                .as_deref()
                .map(serde_json::from_slice)
                .transpose()?,
            Some(Attempt::Pending)
        ) {
            return Err(ClientError::DeliveryUnknown);
        }
        let mut created = match self.attempts.borrow().get(&path).cloned() {
            Some(Attempt::Complete(id, result)) => return Ok((id, result)),
            Some(Attempt::Created(id)) => Some(id),
            _ => None,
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
        let attempt = match &result {
            Ok((id, result)) if result.skipped_count == 0 => {
                Some(Attempt::Complete(id.clone(), result.clone()))
            }
            Err(ClientError::DeliveryUnknown) => return result,
            Err(ClientError::Rejected { .. }) => None,
            _ => created.map(Attempt::Created),
        };
        if let Some(attempt) = attempt {
            self.attempts.borrow_mut().insert(path, attempt);
        } else {
            self.attempts.borrow_mut().remove(&path);
        }
        // If releasing the claim fails, it still prevents a second write.
        let _ = platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite { key, value: None }],
            )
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
        platform::Storage,
        testing::{
            CallKind,
            environment::{EnvironmentPlatform, FakeEnvironment, shell},
        },
    };
    use futures::{FutureExt, executor::LocalPool, task::LocalSpawnExt};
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
        assert!(
            matches!(
                scans.bind(&scan, &f.keys()),
                Err(ClientError::SessionChanged)
            ),
            "the old scan must still be refused after an identical new answer"
        );
        let current = scans.snapshot().value.expect("new scan");
        assert!(scans.bind(&current, &f.keys()).is_ok());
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
    fn a_new_welcome_imports_history_again_after_a_confirmed_import() {
        let mut f = Fixture::new(true);
        let scans = f.scans();
        let scan = scans.snapshot().value.expect("scan");
        let plan = scans.bind(&scan, &f.keys()).expect("bind");
        let key = StorageKey::new(
            "welcome-import-attempt",
            Some(f.environment.clone()),
            "/existing/source",
        );
        let platform = f.server.platform();
        f.pool.run_until(platform.write(
            StorageArea::Ordinary,
            vec![StorageWrite {
                key: key.clone(),
                value: Some(json!({"Complete":["saved-project",{"importedCount":9,"skippedCount":0}]}).to_string().into_bytes()),
            }],
        )).expect("seed completed record from an earlier version");
        f.server
            .reply(IMPORT, Ok(json!({"importedCount":2,"skippedCount":0})));
        let mut first = ImportSummary::default();
        f.pool
            .run_until(plan.run(&mut first))
            .expect("first import");
        assert_eq!(first.imported_count, 2);
        assert_eq!(
            f.pool
                .run_until(platform.get(StorageArea::Ordinary, key))
                .expect("claim"),
            None
        );
        let same_page = scans.bind(&scan, &f.keys()).expect("bind again");
        f.pool
            .run_until(same_page.run(&mut first))
            .expect("confirmed result");
        assert_eq!(
            f.server.calls(IMPORT).len(),
            1,
            "same page reuses the result"
        );
        let service = f.client.first_run();
        f.pool.run_until(service.complete()).expect("finish setup");

        f.server
            .reply(IMPORT, Ok(json!({"importedCount":5,"skippedCount":0})));
        f.server.reply(SCAN, Ok(Fixture::scan(true)));
        let fresh = f.plan();
        let mut second = ImportSummary::default();
        f.pool
            .run_until(fresh.run(&mut second))
            .expect("later import");
        assert_eq!(f.server.calls(IMPORT).len(), 2);
        assert_eq!(second.imported_count, 5);
    }

    #[test]
    fn a_rejected_import_retries_with_a_new_project_id() {
        let mut f = Fixture::new(false);
        let scans = f.scans();
        let scan = scans.snapshot().value.expect("scan");
        let mut created = shell(&[])["projects"][0].clone();
        created["deletedAt"] = json!(null);
        f.server.reply(CREATE, Ok(created.clone()));
        f.server.reply(
            IMPORT,
            Err(json!({
                "_tag": "AgentSessionImportProjectNotFoundError", "projectId": "deleted"
            })),
        );
        let mut first = ImportSummary::default();
        let plan = scans.bind(&scan, &f.keys()).expect("bind");
        f.pool
            .run_until(plan.run(&mut first))
            .expect("reported failure");
        assert_eq!(first.failed_projects, 1);

        f.server.reply(CREATE, Ok(created));
        f.server
            .reply(IMPORT, Ok(json!({"importedCount":1,"skippedCount":0})));
        let retry = scans.bind(&scan, &f.keys()).expect("retry");
        let mut second = ImportSummary::default();
        f.pool.run_until(retry.run(&mut second)).expect("import");
        let imports = f.server.calls(IMPORT);
        assert_eq!(f.server.calls(CREATE).len(), 2);
        assert_ne!(imports[0]["projectId"], imports[1]["projectId"]);
        assert_eq!(second.imported_count, 1);
    }

    #[test]
    fn a_visible_scan_binds_during_and_after_a_failed_rescan() {
        let mut f = Fixture::new(true);
        let scans = f.scans();
        let visible = scans.snapshot().value.expect("first scan");
        let rescan = f.server.defer_reply(SCAN);
        scans.refresh();
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(SCAN).len(), 2);
        let in_flight = scans.bind(&visible, &f.keys());

        rescan.send(Err(json!({
            "_tag": "AgentSessionScanError", "operation": "read-settings", "cause": "unavailable"
        }))).expect("failed rescan");
        f.pool.run_until_stalled();
        assert!(scans.snapshot().error.is_some());
        let retained = scans.bind(&visible, &f.keys());
        assert!(in_flight.is_ok(), "initial scan binds during a rescan");
        let plan = retained.expect("initial scan binds after a failed rescan");
        f.server
            .reply(IMPORT, Ok(json!({"importedCount":1,"skippedCount":0})));
        f.pool
            .run_until(plan.run(&mut ImportSummary::default()))
            .expect("import");
        assert_eq!(f.server.calls(IMPORT).len(), 1);
    }

    #[test]
    fn waiting_to_open_an_imported_project_refuses_a_replaced_session() {
        let mut f = Fixture::new(true);
        let service = f.client.first_run();
        let project = ProjectKey {
            environment: f.environment.clone(),
            project: ProjectId("not-yet-visible".into()),
        };
        let (tx, mut rx) = futures::channel::oneshot::channel();
        f.pool
            .spawner()
            .spawn_local(async move {
                let _ = tx.send(service.open_imported_project(project).await);
            })
            .expect("start landing wait");
        f.pool.run_until_stalled();
        assert!(rx.try_recv().expect("landing task").is_none());
        f.client.store().begin_session(f.environment.clone());
        f.pool.run_until_stalled();
        assert!(matches!(
            rx.try_recv(),
            Ok(Some(Err(ClientError::SessionChanged)))
        ));
    }

    #[test]
    fn an_import_endpoint_requires_operate_permission() {
        let mut f = Fixture::new(true);
        let plan = f.plan();
        f.client
            .client(&f.environment)
            .expect("paired client")
            .session()
            .expect("session")
            .update_grants(crate::permissions::SessionGrants {
                scopes: ["orchestration:read".into()].into(),
                valid: true,
            });
        assert!(matches!(plan.endpoint(), Err(ClientError::SessionChanged)));
    }

    #[test]
    fn import_checks_the_binding_again_after_project_creation() {
        let mut f = Fixture::new(false);
        let plan = f.plan();
        let creation = f.server.defer_reply(CREATE);
        let mut summary = ImportSummary::default();
        let import = plan.run(&mut summary);
        futures::pin_mut!(import);
        assert!(import.as_mut().now_or_never().is_none());
        f.pool.run_until_stalled();
        assert_eq!(f.server.calls(CREATE).len(), 1);

        let mut project = shell(&[])["projects"][0].clone();
        project["deletedAt"] = json!(null);
        creation.send(Ok(project)).expect("creation reply");
        f.pool.run_until_stalled();
        // The old transport has buffered a reply while the store installs a new session.
        f.client.store().begin_session(f.environment.clone());
        let outcome = import.as_mut().now_or_never();
        assert!(
            matches!(outcome, Some(Err(ClientError::SessionChanged))),
            "{outcome:?}"
        );
        assert!(f.server.calls(IMPORT).is_empty());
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
