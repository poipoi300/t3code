//! The only contact surface with `t3-orchestration`; compiled with the `orchestration` feature.
//!
//! The adapter owns one [`TransportService`] and exposes exactly the operations the RPC
//! handlers and HTTP routes need, so that sibling API movement is absorbed here.
use futures::{Stream, stream::BoxStream};
use std::sync::Arc;
use t3_contracts::log_safe::LogTag as _;
use t3_contracts::{
    base_schemas::{IsoDateTime, ThreadId},
    environment::{ORCHESTRATION_PROTOCOL_HEADER, ORCHESTRATION_PROTOCOL_VERSION_TEXT},
    orchestration_v2::*,
};
use t3_orchestration::{
    api::{Clock, ProjectionReader, ShellQuery, SnapshotWindow},
    ports::transport::{
        http::OrchestrationHttpRead,
        live_stream_budget::LiveStreamLimits,
        thread_history_paging::{
            THREAD_HISTORY_SNAPSHOT_ROW_LIMIT, ThreadHistoryPagePolicy,
            build_bounded_thread_projection,
        },
        wire_projection::project_thread_projection_for_wire,
    },
    projections::store::ProjectionStore,
    runtime::{commit::EventSink, worker::OutboxSignals},
    stores::StoreDatabase,
    stores::projects,
    transport::service::TransportService,
};

pub use t3_orchestration::{
    error::Error as OrchestrationError, ports::transport::http::HttpReadError,
};

/// Body of the 426 answer shared by `GET /ws` and the orchestration HTTP reads.
pub fn protocol_mismatch_body() -> serde_json::Value {
    serde_json::json!({
        "code": "orchestration_protocol_incompatible",
        "message": "Update this client to support orchestration protocol 2.",
        "orchestrationProtocolVersion": 2,
    })
}

/// Name of the header an orchestration HTTP read must carry with the value `"2"`.
pub const PROTOCOL_HEADER: &str = ORCHESTRATION_PROTOCOL_HEADER;

/// `true` when the (already lower-cased) header value is exactly the supported version.
pub fn protocol_header_accepted(value: Option<&str>) -> bool {
    value == Some(ORCHESTRATION_PROTOCOL_VERSION_TEXT)
}

pub type OrchestrationResult<T> = std::result::Result<T, OrchestrationError>;

/// UTC wall clock formatted like JavaScript's `Date.prototype.toISOString`.
pub struct SystemClock;
impl Clock for SystemClock {
    fn now(&self) -> IsoDateTime {
        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        iso_from_unix_millis(i64::try_from(millis).unwrap_or(i64::MAX))
    }
}

pub fn iso_from_unix_millis(millis: i64) -> IsoDateTime {
    let days = millis.div_euclid(86_400_000);
    let of_day = millis.rem_euclid(86_400_000);
    // Civil-from-days (H. Hinnant), valid for the full proleptic Gregorian range.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    t3_contracts::wire::WireDateTime(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1_000 % 60,
        of_day % 1_000
    ))
}

/// The files of dismissed and closed guest messages are deleted by `attachment.cleanup`; without a
/// workspace the effect keeps its typed refusal.
pub(crate) fn bind_cleanup(
    ports: &mut t3_orchestration::composition::RuntimePorts,
    cleanup: Option<Arc<dyn t3_orchestration::api::ResourceCleanup>>,
) {
    if let Some(cleanup) = cleanup {
        ports.cleanup = cleanup;
    }
}

pub struct OrchestrationAdapter {
    transport: Arc<TransportService>,
    events: Arc<EventSink>,
    /// The composed runtime (commands, worker, recovery); `None` for a read-only adapter.
    runtime: Option<Arc<t3_orchestration::composition::OrchestrationRuntime>>,
    /// Provider rows for offered runtime modes; fed by `follow_providers` once the provider
    /// domain has started (it starts after this runtime, before any turn can run).
    provider_snapshots: Option<ProviderSnapshots>,
    provider_source: Option<Arc<crate::adapters::native_providers::ProviderSource>>,
    /// Set by the first shutdown; native providers stop this runtime before the provider domain.
    stopped: std::sync::atomic::AtomicBool,
    /// The repository each checkpoint scope was bound to (t3-git H-1), kept in the state folder.
    repository_bindings: Option<Arc<RepositoryBindings>>,
    #[cfg(all(feature = "local-services", feature = "git"))]
    checkpoints: Option<Arc<t3_orchestration::runtime::checkpoints::GitCheckpointBackend>>,
}

type RepositoryBindings = t3_orchestration::runtime::repository_bindings::FileRepositoryBindings;

type ProviderSnapshots = tokio::sync::watch::Sender<Arc<Vec<t3_contracts::server::ServerProvider>>>;

pub use t3_orchestration::provider::ProviderAdapter;

/// The launch host's workspace preparation and settings, folders, naming and setup scripts.
pub type LaunchPorts = (
    Arc<dyn t3_orchestration::api::WorkspaceBackend>,
    Arc<dyn t3_orchestration::ports::checkpoints_forks::thread_launch_service::LaunchHost>,
);

/// Server settings as the runtime's settings port: reads the live snapshot and follows changes
/// until shutdown.
#[cfg(feature = "local-services")]
struct LiveSettings {
    settings: Arc<t3_config::settings::SettingsService>,
    current: tokio::sync::watch::Receiver<Arc<t3_contracts::settings::ServerSettings>>,
}
#[cfg(feature = "local-services")]
impl LiveSettings {
    async fn start(
        settings: Arc<t3_config::settings::SettingsService>,
        shutdown: tokio_util::sync::CancellationToken,
    ) -> crate::Result<Self> {
        let mut changes = settings.subscribe_changes();
        let snapshot = settings
            .snapshot()
            .await
            .map_err(|e| crate::Error::Service(e.to_string()))?;
        let (sender, current) = tokio::sync::watch::channel(Arc::new(snapshot));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    changed = changes.recv() => match changed {
                        Some(next) => { sender.send_replace(Arc::new(next)); }
                        None => break,
                    },
                }
            }
        });
        Ok(Self { settings, current })
    }
}
#[cfg(feature = "local-services")]
#[async_trait::async_trait]
impl t3_orchestration::api::SettingsService for LiveSettings {
    async fn get(&self) -> OrchestrationResult<t3_contracts::settings::ServerSettings> {
        self.settings
            .snapshot()
            .await
            .map_err(|_| OrchestrationError::Unsupported("server settings unreadable"))
    }
    fn subscribe(
        &self,
    ) -> OrchestrationResult<
        tokio::sync::watch::Receiver<Arc<t3_contracts::settings::ServerSettings>>,
    > {
        Ok(self.current.clone())
    }
}

/// What a checkpoint file restore needs from the host (t3-git H-2).
pub struct RestorePorts {
    /// The thread's terminals and setup scripts, held through a restore.
    pub writers: Arc<dyn t3_orchestration::api::ThreadWriters>,
    /// Managed worktree folders at start, where rollback may recreate a missing worktree.
    pub managed_worktrees: Vec<std::path::PathBuf>,
    #[cfg(all(feature = "local-services", feature = "workspace"))]
    pub authority: Arc<crate::workspaces::EnvironmentWorkspaces>,
}

#[cfg(all(feature = "local-services", feature = "workspace"))]
struct ThreadRestore {
    database: StoreDatabase,
    checkpoints: Arc<t3_orchestration::runtime::checkpoints::GitCheckpointBackend>,
    authority: Arc<crate::workspaces::EnvironmentWorkspaces>,
    leases: Arc<t3_workspace::leases::WorkspaceLeases>,
    scratch: std::path::PathBuf,
}

#[cfg(all(feature = "local-services", feature = "workspace"))]
#[async_trait::async_trait]
impl t3_orchestration::api::ThreadWorktreeRestore for ThreadRestore {
    async fn restore(&self, thread: OrchestrationV2AppThread) -> OrchestrationResult<bool> {
        use t3_orchestration::ports::checkpoints_forks::checkpoint_restore_safety::expanded_id;
        use t3_workspace::restore::{RestoreOutcome, WorktreeRestore};
        let Some(path) = thread.worktree_path else {
            return Ok(false);
        };
        let id = expanded_id(&thread.project_id)?;
        let Some(project) = self
            .database
            .read(move |db| projects::get(db, &id, false))
            .await?
        else {
            return Ok(false);
        };
        let root = std::path::Path::new(&project.workspace_root);
        let restore = WorktreeRestore {
            leases: self.leases.clone(),
            managed_roots: self.authority.managed_directories().await,
            scratch_root: self.scratch.clone(),
        };
        use t3_orchestration::ports::checkpoints_forks::checkpoint_rollback_service::REPOSITORY_CHANGED_OPERATION;
        let mut before = None;
        let source = async {
            let (git, binding, saved) = self
                .checkpoints
                .worktree_source(root.to_owned(), path.0.clone().into())
                .await
                .map_err(|error| match error {
                    OrchestrationError::Service {
                        operation: REPOSITORY_CHANGED_OPERATION,
                        ..
                    } => t3_workspace::Error::Git(t3_git::GitError::RepositoryChanged {
                        path: root.into(),
                        detail: "The project folder no longer matches its recorded repository.",
                    }),
                    error => t3_workspace::Error::Invalid(error.to_string()),
                })?;
            before = Some(saved);
            Ok((git, binding))
        };
        let outcome = restore
            .restore(
                Some(root),
                Some(std::path::Path::new(&path.0)),
                thread.branch.as_ref().map(|b| b.0.as_str()),
                source,
            )
            .await
            .map_err(|error| {
                let cause = match &error {
                    t3_workspace::Error::WorktreeRecreate { source, .. } => source.as_ref(),
                    error => error,
                };
                if let t3_workspace::Error::Git(t3_git::GitError::RepositoryChanged {
                    detail,
                    ..
                }) = cause
                {
                    return OrchestrationError::Service {
                        operation: REPOSITORY_CHANGED_OPERATION,
                        detail: (*detail).into(),
                    };
                }
                OrchestrationError::Service {
                    operation: "worktree.recreate",
                    detail: error.to_string(),
                }
            })?;
        match outcome {
            RestoreOutcome::CheckoutCreated => {
                self.checkpoints
                    .record_recreated(before.ok_or(OrchestrationError::Unsupported(
                        "missing checkout recovery source",
                    ))?)
                    .await?
            }
            RestoreOutcome::Unchanged => {
                self.checkpoints
                    .finish_pending_binding(std::path::Path::new(&path.0))
                    .await?
            }
            RestoreOutcome::ScratchCreated => {}
        }
        Ok(outcome == RestoreOutcome::CheckoutCreated)
    }
}

impl OrchestrationAdapter {
    /// Starts the composed runtime (`t3_orchestration::composition`): recovery runs before this
    /// returns. Host ports supplied here: the database, the provider registry over `providers`,
    /// Git checkpoints, the system clock and live settings. Every other port keeps its typed
    /// `Unsupported` default (launch environment, titles, pull requests, workspaces, cleanup).
    #[cfg(feature = "local-services")]
    // One parameter per host port group the composition root hands over, in its start order.
    #[allow(clippy::too_many_arguments)]
    pub async fn start(
        context: &crate::services::DomainContext<'_>,
        providers: Vec<Arc<dyn ProviderAdapter>>,
        dev_replay: bool,
        credentials: Option<
            Arc<dyn t3_orchestration::ports::sessions_recovery::provider_session_manager::SessionCredentials>,
        >,
        titles: Option<Arc<dyn t3_orchestration::api::TitleGenerator>>,
        launch: Option<LaunchPorts>,
        restore: RestorePorts,
        git_workers: Option<t3_git::Git>,
        attachments: Option<Arc<dyn t3_orchestration::api::AttachmentBackend>>,
        attachment_cleanup: Option<Arc<dyn t3_orchestration::api::ResourceCleanup>>,
        acp_attachments: Option<t3_orchestration::adapters::acp::AcpAttachmentSource>,
    ) -> crate::Result<Arc<Self>> {
        use t3_orchestration::{
            composition::{OrchestrationRuntime, RandomIds, RuntimePorts},
            ports::sessions_recovery::provider_adapter_registry::{
                AdapterRegistration, AdapterRegistry,
            },
            runtime::checkpoints::GitCheckpointBackend,
        };
        let service = |e: &dyn std::fmt::Display| crate::Error::Service(e.to_string());
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let mut registrations: Vec<AdapterRegistration> = providers
            .into_iter()
            .map(|adapter| AdapterRegistration {
                continuation_key: format!(
                    "{}:instance:{}",
                    adapter.driver().0,
                    adapter.instance_id().0
                ),
                adapter,
                enabled: true,
                credential_access: Vec::new(),
            })
            .collect();
        // TypeScript's dev server seeds this free ACP agent (`devReplay`, "Replay (dev)").
        if dev_replay {
            registrations.push(t3_orchestration::adapters::acp::dev_replay_registration(
                clock.clone(),
                Arc::new(RandomIds),
                true,
                acp_attachments,
            ));
        }
        // Native instances join once the provider domain has started (`native_providers`).
        let provider_source = crate::adapters::native_providers::ProviderSource::new(registrations);
        // Every checkpoint operation runs against the repository saved for its scope, after
        // restarts too (t3-git H-1).
        let repository_bindings = Arc::new(RepositoryBindings::new(
            context
                .local
                .config
                .paths
                .state_dir
                .join("repository-bindings.json"),
        ));
        let checkpoints = Arc::new(
            GitCheckpointBackend::new(move |cwd| {
                let git = t3_git::Git::new(cwd);
                match &git_workers {
                    Some(workers) => git.with_worker_fence(workers),
                    None => git,
                }
            })
            .with_repository_bindings(repository_bindings.clone()),
        );
        let mut ports = RuntimePorts::new(
            StoreDatabase(context.database.clone()),
            Arc::new(AdapterRegistry::from_instance_source(
                provider_source.clone(),
            )),
            checkpoints.clone(),
            clock,
        );
        #[cfg(feature = "workspace")]
        {
            ports.worktree_restore = Some(Arc::new(ThreadRestore {
                database: StoreDatabase(context.database.clone()),
                checkpoints: checkpoints.clone(),
                authority: restore.authority,
                leases: Arc::default(),
                scratch: context.local.config.paths.base_dir.join("scratch"),
            }));
        }
        // Checkpoint rollback with its worktree recovery; without it every rollback is refused.
        // The managed folders are those at start: a recovery outside them is refused.
        ports.rollback_workspaces = Some(Arc::new(
            t3_orchestration::runtime::checkpoints::GitRollbackWorkspaceRecovery {
                backend: checkpoints.clone(),
                database: StoreDatabase(context.database.clone()),
                managed_roots: restore.managed_worktrees,
            },
        ));
        // `orchestration.launchThread` and launch workspace preparation (`adapters/launch.rs`).
        if let Some((workspaces, host)) = launch {
            ports.workspaces = workspaces;
            ports.launch = Some(Arc::new(
                t3_orchestration::runtime::checkpoints::GitLaunchEnvironment::new(
                    checkpoints.clone(),
                    host,
                ),
            ));
        }
        ports.settings = Arc::new(
            LiveSettings::start(context.local.settings.clone(), context.shutdown.clone()).await?,
        );
        // The organisation's managed policy has one reader: the runtime caps thread creation and
        // mode changes from it and wraps the turn policy below (`CeilingRuntimePolicy`).
        ports.managed_policy = context.local.managed_policy.clone();
        // `thread-title.generate` effects (textgen adapter); `None` keeps the typed refusal.
        ports.titles = titles;
        // `orchestration.getWorkflowScript`: contained reads under `<home>/.claude/projects`.
        #[cfg(feature = "workspace")]
        {
            ports.workflow_files = Some(crate::adapters::workflow_files::workflow_files(
                &context.account_home,
            ));
        }
        // Each provider session opens with its thread's MCP credential (`adapters/mcp.rs`).
        ports.credentials = credentials;
        // A file restore holds the thread's terminals and setup scripts (t3-git H-2).
        ports.thread_writers = Some(restore.writers);
        // Turns run in the project's root, in the modes their provider instance offers.
        let (provider_snapshots, offered) = tokio::sync::watch::channel(Arc::new(Vec::new()));
        ports.provider_snapshots = Some(offered.clone());
        ports.policy = {
            use t3_orchestration::ports::decisions::runtime_policy::{
                ProjectRuntimePolicy, RuntimePolicyOverride, SnapshotRuntimeModes,
            };
            ProjectRuntimePolicy::configured(
                StoreDatabase(context.database.clone()),
                Arc::new(SnapshotRuntimeModes::new(offered)),
                None,
                RuntimePolicyOverride::default(),
                None,
            )
        };
        // Pending uploads claimed on send (`adapters/attachments.rs`).
        if let Some(attachments) = attachments {
            ports.attachments = attachments;
        }
        // The files of dismissed and closed guest messages are deleted by `attachment.cleanup`.
        bind_cleanup(&mut ports, attachment_cleanup);
        let runtime = OrchestrationRuntime::start(ports)
            .await
            .map_err(|e| service(&e))?;
        let recovery = runtime.delegated_recovery();
        for failure in &recovery.failures {
            t3_contracts::log::warn!(
                phase = failure.phase.log_tag(),
                thread = failure.thread_id.as_ref(),
                error = failure.cause.loggable(),
                "delegated task recovery failed"
            );
        }
        log_lifecycle_failures(&runtime);
        let runtime = Arc::new(runtime);
        bind_project_folders(&runtime, context.shutdown.clone())?;
        Ok(Arc::new(Self {
            transport: runtime.transport.clone(),
            events: Arc::new(runtime.events.clone()),
            runtime: Some(runtime),
            provider_snapshots: Some(provider_snapshots),
            provider_source: Some(provider_source),
            stopped: Default::default(),
            repository_bindings: Some(repository_bindings),
            #[cfg(all(feature = "local-services", feature = "git"))]
            checkpoints: Some(checkpoints),
        }))
    }

    /// The repository saved for `scope` (t3-git H-1), for Git reads outside checkpoint operations:
    /// apply it with `Git::with_repository_binding`, which refuses with `RepositoryChanged` when
    /// the folder now belongs elsewhere. `None` when the scope was never bound. Keys are the
    /// folder exactly as the project or thread records it.
    /// `Some(None)`: recorded when the folder was not a repository (re-review 4 F3). The record is
    /// the checkpoint backend's `{"repository": binding | null}`.
    pub async fn repository_binding(
        &self,
        scope: &std::path::Path,
    ) -> OrchestrationResult<Option<Option<t3_git::RepositoryBinding>>> {
        use t3_orchestration::api::RepositoryBindingStore;
        #[derive(serde::Deserialize)]
        struct Saved {
            repository: Option<t3_git::RepositoryBinding>,
        }
        let Some(bindings) = &self.repository_bindings else {
            return Ok(None);
        };
        Ok(bindings
            .get(scope)
            .await?
            .map(serde_json::from_value::<Saved>)
            .transpose()?
            .map(|saved| saved.repository))
    }

    #[cfg(all(feature = "local-services", feature = "git"))]
    pub(crate) async fn record_created_repository(
        &self,
        scope: &std::path::Path,
        identity: &t3_git::RepositoryBinding,
    ) -> OrchestrationResult<()> {
        self.checkpoints
            .as_ref()
            .ok_or(OrchestrationError::Unsupported("repository binding store"))?
            .record_created_repository(scope, identity)
            .await
    }

    /// Records the repository now in `scope` as trusted (`OrchestrationRuntime::trust_repository`):
    /// only at the user's request or for a repository the server itself just created there.
    pub async fn trust_repository(&self, scope: &std::path::Path) -> OrchestrationResult<()> {
        self.runtime()?.trust_repository(scope.to_owned()).await
    }

    /// Every committed project and orchestration event, shared rather than cloned per receiver.
    pub fn subscribe_events(
        &self,
    ) -> Option<
        tokio::sync::broadcast::Receiver<
            Arc<t3_contracts::application_event::ApplicationStoredEvent>,
        >,
    > {
        t3_orchestration::api::EventCommitter::subscribe_shared(self.events.as_ref()).ok()
    }

    /// The registry's instance source, which the provider domain's instances are bound into.
    pub fn provider_source(
        &self,
    ) -> Option<&Arc<crate::adapters::native_providers::ProviderSource>> {
        self.provider_source.as_ref()
    }

    /// Feeds the runtime's provider snapshot from the provider service until shutdown.
    #[cfg(feature = "providers")]
    pub async fn follow_providers(
        &self,
        service: Arc<t3_provider::service::ProviderService>,
        shutdown: tokio_util::sync::CancellationToken,
    ) {
        let Some(snapshots) = self.provider_snapshots.clone() else {
            return;
        };
        let mut changes = service.subscribe();
        snapshots.send_replace(Arc::new(service.get_providers().await.0));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    changed = changes.changed() => if changed.is_err() { break },
                }
                snapshots.send_replace(Arc::new(service.get_providers().await.0));
            }
        });
    }

    /// The composed runtime, for host services that commit alongside it (projects).
    pub fn composed(&self) -> Option<&Arc<t3_orchestration::composition::OrchestrationRuntime>> {
        self.runtime.as_ref()
    }

    fn runtime(&self) -> OrchestrationResult<&t3_orchestration::composition::OrchestrationRuntime> {
        self.runtime
            .as_deref()
            .ok_or(OrchestrationError::Unsupported(
                "orchestration runtime not started",
            ))
    }

    /// `orchestration.dispatchCommand`: the client command with user provenance, through intake.
    pub async fn dispatch_command(
        &self,
        ctx: &crate::registry::Context,
        command: OrchestrationV2Command,
    ) -> OrchestrationResult<OrchestrationV2DispatchCommandResult> {
        use t3_orchestration::ports::thread_project::thread_management_service::with_creation_provenance;
        let draft_to_discard = match &command {
            OrchestrationV2Command::ThreadDelete(delete)
                if delete.only_if_unstarted_message_id.is_some() =>
            {
                Some(delete.thread_id.clone())
            }
            _ => None,
        };
        let value = serde_json::to_value(&command)?;
        let source = match value.get("creationSource") {
            Some(source) => serde_json::from_value(source.clone())?,
            None => t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        };
        let command = with_creation_provenance(
            command,
            t3_contracts::orchestration_v2::OrchestrationV2Actor::User,
            source,
        )?;
        let command: OrchestrationV2ServerCommand =
            serde_json::from_value(serde_json::to_value(command)?)?;
        #[cfg(feature = "workspace")]
        use t3_orchestration::ports::runs_ingestion::thread_message_intake::AttachmentReferenceResolver;

        let intake = super::attachments::session_intake(ctx, &self.runtime()?.intake);
        #[cfg(feature = "workspace")]
        let resolver = ctx
            .services
            .domain::<super::attachments::AttachmentsAdapter>();
        #[cfg(feature = "workspace")]
        let resolver = resolver
            .as_deref()
            .map(|adapter| adapter as &dyn AttachmentReferenceResolver);
        #[cfg(not(feature = "workspace"))]
        let resolver = None;
        let receipt = intake
            .dispatch_command_with_resolver(command, resolver)
            .await?;
        let mut result = serde_json::json!({"sequence": receipt.result_sequence});
        if let Some(thread) = draft_to_discard {
            let retired = self
                .runtime()?
                .projections
                .thread(thread)
                .await?
                .is_some_and(|thread| thread.deleted_at.is_some());
            result["discardedUnstartedDraft"] = retired.into();
        }
        Ok(serde_json::from_value(result)?)
    }

    /// `orchestration.stopWorkflow`.
    pub async fn stop_workflow(
        &self,
        input: OrchestrationV2StopWorkflowInput,
    ) -> OrchestrationResult<()> {
        self.runtime()?.stop.stop_workflow(input, None).await
    }

    /// `orchestration.forceStopThread`.
    pub async fn force_stop_thread(
        &self,
        input: OrchestrationV2ForceStopThreadInput,
    ) -> OrchestrationResult<OrchestrationV2ForceStopThreadResult> {
        self.runtime()?.stop.force_stop_thread(input).await
    }

    pub fn from_database(database: t3_persistence::Database) -> Arc<Self> {
        let database = StoreDatabase(database);
        let projections = Arc::new(ProjectionStore::new(database.clone()));
        let events = Arc::new(EventSink::new(
            database.clone(),
            projections.clone(),
            Arc::new(SystemClock),
            OutboxSignals::default(),
        ));
        Arc::new(Self::new(
            Arc::new(TransportService::new(projections, events.clone(), database)),
            events,
        ))
    }

    pub fn new(transport: Arc<TransportService>, events: Arc<EventSink>) -> Self {
        Self {
            transport,
            events,
            runtime: None,
            provider_snapshots: None,
            provider_source: None,
            stopped: Default::default(),
            repository_bindings: None,
            #[cfg(all(feature = "local-services", feature = "git"))]
            checkpoints: None,
        }
    }

    /// Scope-checked HTTP reads (`/api/orchestration/*`); the caller supplies the session scopes.
    pub fn http_read(&self) -> OrchestrationHttpRead<'_> {
        OrchestrationHttpRead {
            service: &self.transport,
        }
    }

    /// `orchestration.getThreadProjection`: one bounded compatibility snapshot.
    pub async fn thread_projection(
        &self,
        thread_id: ThreadId,
    ) -> OrchestrationResult<OrchestrationV2ThreadProjection> {
        let snapshot = self
            .transport
            .projections
            .snapshot(
                thread_id,
                Some(SnapshotWindow {
                    row_limit: THREAD_HISTORY_SNAPSHOT_ROW_LIMIT,
                    ..Default::default()
                }),
            )
            .await?;
        let mut projection = snapshot.projection;
        project_thread_projection_for_wire(&mut projection)?;
        Ok(build_bounded_thread_projection(
            projection,
            snapshot.snapshot_sequence,
            ThreadHistoryPagePolicy::default(),
        )?
        .projection)
    }

    pub async fn turn_item(
        &self,
        input: OrchestrationV2GetTurnItemInput,
    ) -> OrchestrationResult<OrchestrationV2GetTurnItemResult> {
        let item = self
            .transport
            .projections
            .turn_item(input.thread_id, input.item_id)
            .await?;
        Ok(OrchestrationV2GetTurnItemResult { item })
    }

    pub async fn search_thread(
        &self,
        input: OrchestrationV2SearchThreadInput,
    ) -> OrchestrationResult<OrchestrationV2SearchThreadResult> {
        self.transport.search_thread(input).await
    }

    /// Archived rows with the project shells (repository identity is not enriched here).
    pub async fn archived_shell_snapshot(
        &self,
    ) -> OrchestrationResult<OrchestrationV2ArchivedShellSnapshot> {
        let shells = self
            .transport
            .projections
            .thread_shells(ShellQuery {
                archived: true,
                ..Default::default()
            })
            .await?;
        let projects = self
            .transport
            .database
            .read(|db| projects::list_shells(db, None))
            .await?;
        Ok(OrchestrationV2ArchivedShellSnapshot {
            schema_version: shells.schema_version,
            snapshot_sequence: shells.snapshot_sequence,
            projects,
            threads: shells.archived_threads,
        })
    }

    pub async fn thread_family(
        &self,
        thread_id: ThreadId,
    ) -> OrchestrationResult<OrchestrationV2ThreadFamily> {
        let shells = self
            .transport
            .projections
            .thread_shells(ShellQuery {
                family_of: Some(thread_id),
                ..Default::default()
            })
            .await?;
        Ok(OrchestrationV2ThreadFamily {
            snapshot_sequence: shells.snapshot_sequence,
            threads: shells.threads,
        })
    }

    pub async fn worktree_thread_ids(
        &self,
        worktree_path: String,
    ) -> OrchestrationResult<OrchestrationV2WorktreeThreadIds> {
        let shells = self
            .transport
            .projections
            .thread_shells(ShellQuery {
                worktree_path: Some(worktree_path),
                ..Default::default()
            })
            .await?;
        Ok(OrchestrationV2WorktreeThreadIds {
            thread_ids: shells.threads.into_iter().map(|t| t.id).collect(),
        })
    }

    /// `orchestration.subscribeShell`: the authoritative snapshot (or resume deltas), the
    /// `synchronized` marker, then live deltas. Dropping the stream cancels both workers.
    pub fn subscribe_shell(
        &self,
        input: OrchestrationV2SubscribeShellInput,
    ) -> BoxStream<'static, OrchestrationResult<OrchestrationV2ShellStreamItem>> {
        let transport = self.transport.clone();
        boxed(async_stream::try_stream! {
            let mut subscription = transport
                .subscribe_shell(input, LiveStreamLimits::default())
                .await?;
            while let Some(batch) = subscription.pull().await? {
                for item in batch {
                    yield item.value.clone();
                }
            }
            subscription.close().await?;
        })
    }

    /// `orchestration.subscribeThread`: snapshot or exact-cursor replay, then the live tail.
    ///
    /// The subscription is established before any database read; dropping the stream
    /// cancels its drain task. Items are yielded in the budgeted batches the live buffer
    /// produces, so a slow consumer fails the stream (`Lagged`) instead of growing memory.
    pub fn subscribe_thread(
        &self,
        input: OrchestrationV2SubscribeThreadInput,
    ) -> BoxStream<'static, OrchestrationResult<OrchestrationV2ThreadStreamItem>> {
        let transport = self.transport.clone();
        boxed(async_stream::try_stream! {
            let mut subscription = transport
                .subscribe_thread(input, LiveStreamLimits::default())
                .await?;
            while let Some(batch) = subscription.pull().await? {
                for item in batch {
                    yield item.value.clone();
                }
            }
            subscription.close().await?;
        })
    }
}

impl OrchestrationAdapter {
    /// `orchestration.subscribePromptSuggestion`: the thread's latest suggestion, then each
    /// replacement; the session manager clears it for a deleted thread.
    pub fn subscribe_prompt_suggestion(
        &self,
        thread: ThreadId,
    ) -> BoxStream<'static, OrchestrationResult<OrchestrationV2PromptSuggestion>> {
        let sessions = self.runtime().map(|runtime| runtime.sessions.clone());
        boxed(async_stream::try_stream! {
            let mut suggestions = sessions?.subscribe_prompt_suggestion(thread).await?;
            loop {
                let current = suggestions.borrow_and_update().clone();
                yield current;
                if suggestions.changed().await.is_err() {
                    break;
                }
            }
        })
    }
}

/// Committed-event consumer failures since start; each consumer keeps running after one.
fn log_lifecycle_failures(runtime: &t3_orchestration::composition::OrchestrationRuntime) {
    for (consumer, error) in runtime.lifecycle_failures() {
        t3_contracts::log::warn!(
            consumer = consumer,
            error = &error,
            "orchestration lifecycle consumer failed"
        );
    }
}

impl OrchestrationAdapter {
    /// `orchestration.getTurnDiff`.
    pub async fn turn_diff(
        &self,
        input: t3_contracts::checkpoint_diff::OrchestrationGetTurnDiffInput,
    ) -> Result<t3_contracts::checkpoint_diff::OrchestrationGetTurnDiffResult, DiffFailure> {
        let runtime = self.runtime().map_err(DiffFailure::Runtime)?;
        runtime
            .checkpoint_diffs
            .get_turn_diff(input)
            .await
            .map_err(DiffFailure::Query)
    }
    /// `orchestration.getFullThreadDiff`.
    pub async fn full_thread_diff(
        &self,
        input: t3_contracts::checkpoint_diff::OrchestrationGetFullThreadDiffInput,
    ) -> Result<t3_contracts::checkpoint_diff::OrchestrationGetFullThreadDiffResult, DiffFailure>
    {
        let runtime = self.runtime().map_err(DiffFailure::Runtime)?;
        runtime
            .checkpoint_diffs
            .get_full_thread_diff(input)
            .await
            .map_err(DiffFailure::Query)
    }
    /// `orchestration.getThreadTitles`.
    pub async fn thread_titles(
        &self,
        ids: Vec<ThreadId>,
    ) -> OrchestrationResult<OrchestrationV2ThreadTitles> {
        self.runtime()?.projections.thread_titles(ids).await
    }
    /// `orchestration.getThreadLinkMetadata`.
    pub async fn thread_link_metadata(
        &self,
        ids: Vec<ThreadId>,
    ) -> OrchestrationResult<std::collections::BTreeMap<ThreadId, OrchestrationV2ThreadLinkMetadata>>
    {
        self.runtime()?.projections.thread_link_metadata(ids).await
    }
    /// `orchestration.getOlderSettledThreads`.
    pub async fn older_settled_threads(
        &self,
        input: OrchestrationV2GetOlderSettledThreadsInput,
    ) -> OrchestrationResult<OrchestrationV2OlderSettledThreadsPage> {
        self.runtime()?
            .projections
            .older_settled_threads(input)
            .await
    }
    /// `GET /api/orchestration/threads/{id}/transcript`, capped at the provider attachment limit.
    pub async fn thread_transcript(
        &self,
        scopes: &[t3_contracts::auth::AuthEnvironmentScope],
        thread_id: ThreadId,
        environment_id: t3_contracts::base_schemas::EnvironmentId,
    ) -> Result<OrchestrationV2ThreadTranscript, HttpReadError> {
        let runtime = self.runtime().map_err(|error| HttpReadError::Internal {
            reason: t3_contracts::environment_http::EnvironmentInternalErrorReason::OrchestrationThreadSnapshotFailed,
            source: error,
        })?;
        self.http_read()
            .thread_transcript(
                scopes,
                &runtime.threads,
                thread_id,
                environment_id,
                t3_contracts::chat_attachment::PROVIDER_SEND_TURN_MAX_FILE_BYTES,
            )
            .await
    }
}

impl OrchestrationAdapter {
    /// `orchestration.subscribeCommandOutput`: the command's output frames until it settles or
    /// the client unsubscribes.
    pub fn subscribe_command_output(
        &self,
        input: OrchestrationV2SubscribeCommandOutputInput,
    ) -> BoxStream<'static, OrchestrationResult<OrchestrationV2CommandOutputFrame>> {
        let hub = self.runtime().map(|runtime| runtime.command_output.clone());
        boxed(async_stream::try_stream! {
            let hub = hub?.ok_or(OrchestrationError::Unsupported("command output backend"))?;
            let mut subscription = hub.subscribe(input).await?;
            while let Some(frame) = subscription.pull().await? {
                yield frame;
            }
        })
    }
    /// `provider.uploadFeedback` (`ws.ts`): the thread's active provider thread (else its
    /// latest) uploads feedback through its live session. `Err` is TypeScript's cause text.
    pub async fn upload_feedback(
        &self,
        thread_id: ThreadId,
        reason: Option<String>,
    ) -> Result<t3_contracts::provider::ProviderUploadFeedbackResult, serde_json::Value> {
        use t3_contracts::orchestration_v2_id_table::IdOrIndex;
        use t3_orchestration::api::SessionDirectory;
        let text = |message: &str| serde_json::Value::String(message.into());
        let runtime = self.runtime().map_err(|e| text(&e.to_string()))?;
        let projection = self
            .transport
            .projections
            .snapshot(thread_id, None)
            .await
            .map_err(|e| text(&e.to_string()))?
            .projection;
        let active = projection.thread.active_provider_thread_id.clone();
        let provider_thread = projection
            .provider_threads
            .iter()
            .find(|candidate| active.as_ref() == Some(&candidate.id))
            .or_else(|| projection.provider_threads.last())
            .cloned();
        let session =
            provider_thread
                .as_ref()
                .and_then(|thread| match &thread.provider_session_id {
                    Some(IdOrIndex::Id(id)) => Some(id.clone()),
                    _ => None,
                });
        let (Some(provider_thread), Some(session)) = (provider_thread, session) else {
            return Err(text("No provider session has run in this thread yet."));
        };
        let Some(live) = runtime
            .sessions
            .get(session)
            .await
            .map_err(|e| text(&e.to_string()))?
        else {
            return Err(text(
                "The provider session is no longer running. Send a message first.",
            ));
        };
        let driver = provider_thread.driver.0.clone();
        let unsupported = || {
            text(&format!(
                "Provider '{driver}' does not support feedback uploads."
            ))
        };
        let Some(extensions) = live.extensions() else {
            return Err(unsupported());
        };
        match extensions.upload_feedback(provider_thread, reason).await {
            Ok(feedback_id) => {
                Ok(t3_contracts::provider::ProviderUploadFeedbackResult { feedback_id })
            }
            Err(t3_orchestration::provider::ProviderError::Unsupported(_)) => Err(unsupported()),
            Err(error) => Err(text(&error.to_string())),
        }
    }
    /// `orchestration.searchThreads`: titles and messages across threads, older settled
    /// threads included.
    pub async fn search_threads(
        &self,
        input: OrchestrationV2SearchThreadsInput,
    ) -> OrchestrationResult<OrchestrationV2SearchThreadsResult> {
        self.runtime()?
            .thread_search
            .as_ref()
            .ok_or(OrchestrationError::Unsupported("thread search backend"))?
            .search_with_older_settled_rows(input)
            .await
    }
    /// `orchestration.searchThreadStream`: progressive find in one thread.
    pub fn search_thread_stream(
        &self,
        input: OrchestrationV2SearchThreadInput,
    ) -> BoxStream<'static, OrchestrationResult<OrchestrationV2SearchThreadResult>> {
        let projections = self.runtime().map(|runtime| runtime.projections.clone());
        boxed(async_stream::try_stream! {
            let mut find = projections?.search_thread_stream(input).await?;
            while let Some(result) = find.pull().await? {
                yield result;
            }
        })
    }
}

/// A diff read fails in the query (typed cause) or because the runtime is absent.
pub enum DiffFailure {
    Query(
        t3_orchestration::ports::checkpoints_forks::checkpoint_diff_query::CheckpointDiffQueryError,
    ),
    Runtime(OrchestrationError),
}
impl DiffFailure {
    pub fn cause(&self) -> serde_json::Value {
        match self {
            Self::Query(error) => error.cause(),
            Self::Runtime(error) => serde_json::json!({"message": error.to_string()}),
        }
    }
}

fn boxed<T: Send + 'static>(
    stream: impl Stream<Item = OrchestrationResult<T>> + Send + 'static,
) -> BoxStream<'static, OrchestrationResult<T>> {
    Box::pin(stream)
}

impl crate::services::DomainRuntime for OrchestrationAdapter {
    fn name(&self) -> &'static str {
        "orchestration"
    }
    /// The runtime's ordered shutdown: producers, launch/title/stop/management, then admission,
    /// provider sessions, worker and reconcile, while the database is still open.
    fn shutdown(&self) -> futures::future::BoxFuture<'_, crate::Result<()>> {
        Box::pin(async move {
            if self.stopped.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return Ok(());
            }
            let stopped = match &self.runtime {
                Some(runtime) => {
                    log_lifecycle_failures(runtime);
                    runtime
                        .shutdown()
                        .await
                        .map_err(|e| crate::Error::Service(e.to_string()))
                }
                None => Ok(()),
            };
            self.events.drain().await;
            stopped
        })
    }
}

/// Binds each project folder when a project is created or re-rooted (t3-git H-1): project
/// commands from RPC, MCP, cloning and start-up bootstrap all commit here. A turn's first
/// checkpoint operation binds the same way, so a folder is bound before any agent writes.
#[cfg(feature = "local-services")]
fn bind_project_folders(
    runtime: &Arc<t3_orchestration::composition::OrchestrationRuntime>,
    shutdown: tokio_util::sync::CancellationToken,
) -> crate::Result<()> {
    use t3_contracts::application_event::{ApplicationProjectEvent, ApplicationStoredEvent};
    use t3_orchestration::api::EventCommitter;
    use tokio::sync::broadcast::error::RecvError;
    let mut events = runtime
        .events
        .subscribe_shared()
        .map_err(|e| crate::Error::Service(e.to_string()))?;
    let runtime = Arc::downgrade(runtime);
    tokio::spawn(async move {
        loop {
            let event = tokio::select! {
                () = shutdown.cancelled() => return,
                event = events.recv() => event,
            };
            let root = match event {
                Ok(event) => match event.as_ref() {
                    ApplicationStoredEvent::Project(event) => match event.as_ref() {
                        ApplicationProjectEvent::Created(event) => {
                            Some(event.payload.workspace_root.0.clone())
                        }
                        ApplicationProjectEvent::MetaUpdated(event) => event
                            .payload
                            .workspace_root
                            .clone()
                            .flatten()
                            .map(|root| root.0),
                        ApplicationProjectEvent::Deleted(_) => None,
                    },
                    ApplicationStoredEvent::Orchestration(_) => None,
                },
                Err(RecvError::Lagged(missed)) => {
                    t3_contracts::log::warn!(
                        missed = missed,
                        "project binder missed events; their folders bind at first checkpoint"
                    );
                    None
                }
                Err(RecvError::Closed) => return,
            };
            let (Some(root), Some(runtime)) = (root, runtime.upgrade()) else {
                continue;
            };
            if let Err(error) = runtime.bind_repository(root.into()).await {
                t3_contracts::log::warn!(
                    error = error.loggable(),
                    "could not record a project folder's repository"
                );
            }
        }
    });
    Ok(())
}
