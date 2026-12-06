//! The composition root: the one object a UI holds.
//!
//! [`ClientRuntime`] owns the saved environments' connections in the app's one [`ClientStore`],
//! the threads screens have open, and the per-environment message delivery. Screens read the
//! store and call these methods; they never touch connections, sessions or credentials. The
//! crate owns no executor, so the UI supplies a spawner for the futures it must keep running.
mod account_binding;
mod automation;
mod composer;
mod composer_attachments;
mod composer_updates;
pub mod first_run;
pub mod lineage;
pub mod outdated_update;
pub mod project_clones;
pub mod server_updates;
mod settings;
pub mod star_prompt;
pub mod usage;
use crate::{
    ClientError, ClientStore,
    authorization::RemoteAuthorization,
    connection::{
        ConnectedClient, ConnectionDiagnosis, ConnectionFailure, ConnectionMode, ConnectionProfile,
        ConnectionState, ConnectionStores, ConnectionTask, ConnectionVia, DiagnosisInput,
        PairingInput, Phase, Route, ThreadLease, Time, prepare_pairing_registration,
        prepare_ssh_registration, present_connection_diagnosis,
        runtime::{LearnRoutes, session_failure, supervise_saved_observed},
    },
    environment::{EnvironmentRegistration, EnvironmentRegistry},
    platform::{NetworkStatus, Platform},
    relay::{
        CloudAccountHandlers, CloudAccountService, DpopSigner, HostDpopSigner, ManagedRelayClient,
        RelayDiscovery, RelayDiscoveryState, RelayError, RelayRouteReview,
    },
    rpc::{RpcEndpoint, RpcMethod, SessionEndpoint, activity::RpcActivity},
    services::{
        command_output::{
            CommandOutputCell, CommandOutputShared, SettledCache, drive_command_output,
        },
        resources::{Resource, ResourcePolicy},
        runtime::Services,
        sessions::{
            EnvironmentStream, QueryConnection, QueryConnectionPhase, ServiceSession, drive_query,
        },
    },
    store::Scope,
    thread_views::composer::send::{PendingMessage, SendService},
    types::{EnvironmentId, Generation, ThreadKey},
};
use futures::{
    FutureExt, StreamExt,
    channel::mpsc,
    future::{AbortHandle, Abortable, LocalBoxFuture},
    lock::Mutex,
    stream::LocalBoxStream,
};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    rc::Rc,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

/// Runs a future on the UI's executor until it finishes or is dropped by its owner.
pub type Spawner = Rc<dyn Fn(LocalBoxFuture<'static, ()>)>;

/// One saved environment as the connection layer sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct EnvironmentEntry {
    pub id: EnvironmentId,
    pub label: String,
    pub state: ConnectionState,
    /// Its saved routes in preference order: direct addresses (LAN, Tailscale, public), the
    /// relay, SSH. `connection::route_kind` names each.
    pub routes: Vec<Route>,
    /// A saved record of this environment (its profile, credential or token) could not be read;
    /// it may not connect until it is paired again or removed.
    pub damaged: bool,
}

pub use crate::services::storage_notice::StorageNotice;
pub use automation::{ScheduledTaskAction, scheduled_task_link, without_scheduled_task_link};

/// T3 Connect: the relay that reaches environments linked to the signed-in account.
#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub relay_url: String,
    pub client_id: t3_contracts::relay::RelayPublicClientId,
}

/// An SSH host the desktop launches T3 Code on (`Platform::ssh_provision`).
#[derive(Clone, Debug)]
pub struct SshPairingInput {
    pub target: t3_contracts::ipc::DesktopSshEnvironmentTargetSchema,
    pub label: Option<String>,
    pub expected_environment: Option<EnvironmentId>,
}

const RELAY_ROUTE_ID: &str = "relay";
/// The first pause before the host's identity is read again after a failed read; it doubles to
/// 32 times this.
const IDENTITY_RETRY_BASE_MS: u64 = 1_000;

struct Relay {
    discovery: RelayDiscovery,
    /// Ends discovery's credential and network watcher.
    task: AbortHandle,
}

struct RuntimeCloudAccount<P: Platform + Clone + 'static> {
    runtime: std::rc::Weak<Inner<P>>,
    discovery: RelayDiscovery,
    active_account: Rc<RefCell<Option<String>>>,
}

impl<P: Platform + Clone + 'static> CloudAccountHandlers for RuntimeCloudAccount<P> {
    fn deactivate(&self) {
        self.active_account.borrow_mut().take();
        self.discovery.credentials_changed();
    }

    fn clean_up(&self, _: Option<String>, _: bool) -> LocalBoxFuture<'_, Result<(), RelayError>> {
        async move {
            if let Some(inner) = self.runtime.upgrade() {
                let platform = inner.platform.clone();
                ClientRuntime { inner }
                    .remove_relay_environments()
                    .await
                    .map_err(|_| RelayError::Storage)?;
                account_binding::store(&platform, None).await;
            }
            Ok(())
        }
        .boxed_local()
    }

    fn prepare(
        &self,
        _: String,
        _: Rc<dyn Fn() -> bool>,
    ) -> LocalBoxFuture<'_, Result<(), RelayError>> {
        futures::future::ready(Ok(())).boxed_local()
    }

    fn activate(&self, account: &str, _: bool) {
        self.active_account.replace(Some(account.into()));
        if let Some(inner) = self.runtime.upgrade() {
            let platform = inner.platform.clone();
            let account = account.to_owned();
            (inner.spawn)(
                async move { account_binding::store(&platform, Some(&account)).await }
                    .boxed_local(),
            );
        }
    }

    fn detach(&self) {
        self.deactivate();
    }
}

/// Whether an environment with these routes keeps its saved name when a relay route joins it:
/// it was paired directly, not through the relay or learned from a server.
fn keeps_saved_name(routes: &[Route]) -> bool {
    routes
        .iter()
        .any(|route| route.mode != ConnectionMode::Relay && !route.id.starts_with("learned:"))
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SendError {
    /// The environment has no live session; the message was not accepted.
    #[error("The environment is not connected.")]
    Disconnected,
    /// The client's validation or the server refused it, with the client's English reason.
    #[error("{0}")]
    Rejected(String),
}

struct Environment<P: Platform + 'static> {
    enabled: bool,
    id: EnvironmentId,
    label: String,
    routes: Vec<Route>,
    client: Option<ConnectedClient>,
    send: Option<SendService<P, SessionEndpoint>>,
    /// Why the last connection attempt failed before a client existed.
    failure: Option<ConnectionFailure>,
    /// Ends this environment's delivery loop and session binding.
    tasks: Vec<AbortHandle>,
    /// Resolves when the connection driver has finished.
    finished: Option<futures::channel::oneshot::Receiver<()>>,
}

struct Inner<P: Platform + Clone + 'static> {
    platform: P,
    store: ClientStore,
    git_panel: Rc<crate::workspace::git_panel::GitPanelState>,
    project_files: Rc<crate::workspace::project_files::FilesState>,
    source: OrchestrationV2CreationSource,
    spawn: Spawner,
    environments: RefCell<Vec<Environment<P>>>,
    /// Open threads: how many opens each has, and its lease once its environment is connected.
    threads: RefCell<BTreeMap<ThreadKey, (usize, Option<ThreadLease>)>>,
    listeners: RefCell<Vec<mpsc::UnboundedSender<()>>>,
    /// `message_changes` subscribers.
    message_listeners: Rc<RefCell<Vec<mpsc::UnboundedSender<()>>>>,
    commands: Services,
    rpc_activity: RpcActivity,
    /// Mounted queries by identity, so every reader of one query shares one driver.
    queries: RefCell<BTreeMap<String, std::rc::Weak<dyn std::any::Any>>>,
    /// Serializes changes to the saved environments (pair, restore, reconnect, remove) so they
    /// apply in the order asked, as TypeScript's registry lease does.
    registry: Mutex<()>,
    thread_operations: Rc<crate::thread_views::thread_ops::ThreadOpsState>,
    terminals: Rc<crate::services::terminal_sessions::TerminalSessionsState>,
    /// Open command rows by identity, so every reader of one row shares one subscription.
    command_outputs: RefCell<BTreeMap<String, std::rc::Weak<CommandOutputShared>>>,
    /// Settled commands' final output, kept until the instant given after the last reader left.
    settled_outputs: crate::services::command_output::SettledCells,
    /// One authorization for every environment, as TypeScript's; relay-capable with a relay.
    authorization: RemoteAuthorization,
    relay: Option<Relay>,
    /// Environments with a saved record the catalog could not read when they last started.
    damaged: RefCell<std::collections::BTreeSet<EnvironmentId>>,
    /// Built by the first restore, taken once by the UI.
    storage_notice: RefCell<Option<StorageNotice>>,
    restored: std::cell::Cell<bool>,
    first_run_gate: RefCell<Option<(EnvironmentId, crate::view_logic::onboarding::FirstRunGate)>>,
    composer_drafts: Rc<crate::thread_views::composer::draft_service::ComposerDraftService<P>>,
    composer_preferences: Rc<crate::thread_views::composer::preferences::ComposerPreferences<P>>,
    composer_models: Rc<crate::thread_views::composer::model_service::ComposerModelState>,
    composer_resumes: crate::thread_views::composer::resume::Resumes,
    composer_updates: crate::services::updates::ServerUpdateService,
    pending_outdated_updates: outdated_update::PendingOutdatedUpdates,
    composer_update_dismissals: crate::thread_views::composer::banners::UpdateDismissals,
    composer_feedback: crate::thread_views::composer::banners::FeedbackStore,
    composer_stash: Rc<crate::thread_views::composer::stash_service::PromptStashState>,
    composer_questions: Rc<crate::thread_views::composer::questions_service::PendingUserInputState>,
    composer_attachments:
        RefCell<BTreeMap<(EnvironmentId, String), composer_attachments::AttachmentDriver>>,
    voice_consent: Rc<crate::voice::consent::VoiceConsentState>,
    voice_microphones: Rc<crate::voice::service::Microphones>,
    composer_task: AbortHandle,
    navigation: crate::navigation::UrlClient<P>,
    new_threads: Rc<crate::navigation::new_thread::NewThreadState>,
    /// This build's hosted app origin (`VITE_HOSTED_APP_URL`); unset means the default.
    hosted_app_url: RefCell<Option<String>>,
    palette_settings_platform: Cell<crate::services::settings::search::SettingsSearchPlatform>,
    /// Screen-independent reset-credit redemptions owned by the runtime so leaving a screen never
    /// cancels an in-flight RPC.
    reset_credits: Rc<usage::ResetCreditState>,
}

impl<P: Platform + Clone + 'static> Drop for Inner<P> {
    fn drop(&mut self) {
        self.composer_task.abort();
        if let Some(relay) = &self.relay {
            relay.task.abort();
        }
        self.threads.get_mut().clear();
        for environment in self.environments.get_mut().drain(..) {
            drop(shut_down(environment));
        }
    }
}

/// Stops everything the environment runs; returns the signal of its driver finishing.
fn shut_down<P: Platform + Clone + 'static>(
    environment: Environment<P>,
) -> Option<futures::channel::oneshot::Receiver<()>> {
    for task in environment.tasks {
        task.abort();
    }
    if let Some(send) = environment.send {
        send.dispose();
    }
    if let Some(client) = environment.client {
        let _ = client.close();
    }
    environment.finished
}

#[derive(Clone)]
pub struct ClientRuntime<P: Platform + Clone + 'static> {
    inner: Rc<Inner<P>>,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    /// The host the runtime was built with, for transports the runtime does not own (the device
    /// mirror's hub requests).
    pub(crate) fn host_platform(&self) -> &P {
        &self.inner.platform
    }

    pub(crate) fn scheduler(&self) -> &crate::services::scheduling::CommandScheduler {
        &self.inner.commands.scheduler
    }

    /// `source` names this client in the threads it creates (web, mobile). Direct, Tailscale
    /// and SSH environments only; [`Self::with_relay`] adds T3 Connect.
    pub fn new(
        platform: P,
        store: ClientStore,
        source: OrchestrationV2CreationSource,
        spawn: Spawner,
    ) -> Self {
        let authorization = RemoteAuthorization::direct(Rc::new(platform.clone()));
        Self::build(platform, store, source, spawn, authorization, None)
    }

    /// [`Self::new`] plus T3 Connect: environments linked to the account the host is signed in
    /// to (`Platform::cloud_token`) are discovered through the relay and connect through it
    /// with the host's DPoP key.
    pub fn with_relay(
        platform: P,
        store: ClientStore,
        source: OrchestrationV2CreationSource,
        spawn: Spawner,
        relay: RelayConfig,
    ) -> Self {
        let shared: Rc<dyn Platform> = Rc::new(platform.clone());
        let signer: Rc<dyn DpopSigner> = Rc::new(HostDpopSigner::new(shared.clone()));
        let client = ManagedRelayClient::new(
            shared.clone(),
            signer.clone(),
            &relay.relay_url,
            relay.client_id,
        );
        let active_account: Rc<RefCell<Option<String>>> = Rc::default();
        let discovery = RelayDiscovery::new(client.clone());
        let authorization = RemoteAuthorization::new(shared.clone(), signer, client)
            .with_active_account(active_account.clone())
            .with_observed_origins(discovery.observed_origins());
        let (task, registration) = AbortHandle::new_pair();
        let runtime = Self::build(
            platform,
            store,
            source,
            spawn.clone(),
            authorization.clone(),
            Some(Relay {
                discovery: discovery.clone(),
                task,
            }),
        );
        let (account, drive_account) = CloudAccountService::new(
            Rc::new(RuntimeCloudAccount {
                runtime: Rc::downgrade(&runtime.inner),
                discovery: discovery.clone(),
                active_account,
            }),
            authorization,
        );
        let observer = account.attach();
        let mut events = shared.events();
        let host = shared.clone();
        let runtime_handle = Rc::downgrade(&runtime.inner);
        let follow_account = async move {
            use futures::future::{Either, select};
            let mut seeded = false;
            let mut failures = 0u32;
            loop {
                match host.cloud_identity().await {
                    Ok(identity) => {
                        failures = 0;
                        let account = identity.map(|identity| identity.account_id);
                        if !seeded {
                            seeded = true;
                            // The routes belong to the account recorded with them: when another
                            // one is signed in now, the follower must see a switch.
                            if let Some(Some(bound)) = account_binding::load(&*host).await
                                && account.as_ref().is_some_and(|current| *current != bound)
                            {
                                observer.observe(Some(Some(bound)));
                            }
                        }
                        observer.observe(Some(account));
                        if let Some(inner) = runtime_handle.upgrade() {
                            ClientRuntime { inner }.restart_without_identity().await;
                        }
                    }
                    // No session source on this host: asking again would not change the answer,
                    // so wait for the host to say something instead of retrying.
                    Err(crate::platform::PlatformError::Unsupported(_)) => failures = 0,
                    Err(_) => failures = failures.saturating_add(1),
                }
                // Wait for the host to say its session changed; while the read is failing, ask
                // again after a growing pause as well.
                let mut retry = (failures > 0).then(|| {
                    host.sleep(IDENTITY_RETRY_BASE_MS << (failures - 1).min(5))
                        .boxed_local()
                });
                loop {
                    let event = match &mut retry {
                        Some(timer) => match select(events.next(), timer).await {
                            Either::Left((event, _)) => event,
                            Either::Right(_) => break,
                        },
                        None => events.next().await,
                    };
                    match event {
                        None => return,
                        Some(
                            crate::platform::PlatformEvent::CredentialsChanged
                            | crate::platform::PlatformEvent::Foreground,
                        ) => break,
                        Some(_) => {}
                    }
                }
            }
        };
        spawn(
            Abortable::new(
                async move {
                    futures::join!(follow_account, drive_account, discovery.run(shared));
                },
                registration,
            )
            .map(|_| ())
            .boxed_local(),
        );
        runtime
    }

    fn build(
        platform: P,
        store: ClientStore,
        source: OrchestrationV2CreationSource,
        spawn: Spawner,
        authorization: RemoteAuthorization,
        relay: Option<Relay>,
    ) -> Self {
        let composer_drafts = Rc::new(
            crate::thread_views::composer::draft_service::ComposerDraftService::new(Rc::new(
                platform.clone(),
            )),
        );
        let composer_preferences = Rc::new(
            crate::thread_views::composer::preferences::ComposerPreferences::new(Rc::new(
                platform.clone(),
            )),
        );
        let (composer_task, composer_registration) = AbortHandle::new_pair();
        let draft_driver = composer_drafts.clone().run();
        let preferences_driver = composer_preferences.clone().run();
        spawn(
            Abortable::new(
                async move {
                    futures::join!(draft_driver, preferences_driver);
                },
                composer_registration,
            )
            .map(|_| ())
            .boxed_local(),
        );
        let runtime = Self {
            inner: Rc::new(Inner {
                navigation: crate::navigation::UrlClient::new(platform.clone()),
                new_threads: Rc::default(),
                composer_drafts,
                composer_preferences,
                composer_task,
                composer_models: Rc::default(),
                composer_resumes: Default::default(),
                composer_updates: Default::default(),
                pending_outdated_updates: Rc::default(),
                composer_update_dismissals: Rc::default(),
                composer_feedback: Rc::default(),
                composer_stash: Rc::default(),
                composer_questions: Rc::default(),
                composer_attachments: RefCell::default(),
                voice_consent: Rc::default(),
                voice_microphones: Rc::default(),
                platform,
                store,
                git_panel: Rc::default(),
                project_files: Rc::default(),
                source,
                spawn,
                environments: RefCell::new(Vec::new()),
                threads: RefCell::new(BTreeMap::new()),
                listeners: RefCell::new(Vec::new()),
                message_listeners: Rc::default(),
                commands: Services::default(),
                rpc_activity: RpcActivity::default(),
                queries: RefCell::new(BTreeMap::new()),
                registry: Mutex::new(()),
                thread_operations: Rc::default(),
                terminals: Rc::default(),
                command_outputs: RefCell::new(BTreeMap::new()),
                settled_outputs: Rc::default(),
                authorization,
                relay,
                damaged: RefCell::default(),
                storage_notice: RefCell::default(),
                restored: std::cell::Cell::default(),
                first_run_gate: Default::default(),
                hosted_app_url: RefCell::default(),
                palette_settings_platform: Cell::default(),
                reset_credits: Rc::default(),
            }),
        };
        runtime.timeline_rewind().bind_rewind_attachments(Rc::new(
            composer_attachments::RewindIntake(Rc::downgrade(&runtime.inner)),
        ));
        let inner = Rc::downgrade(&runtime.inner);
        runtime
            .inner
            .rpc_activity
            .bind_fanout_groups(move |environment, thread, command| {
                let runtime = ClientRuntime {
                    inner: inner.upgrade()?,
                };
                let key = ThreadKey {
                    environment: environment.clone(),
                    thread: thread.into(),
                };
                // Fanout group IDs stay on the outbox entries and are absent from the wire.
                runtime
                    .messages(environment)?
                    .pending_messages(&key)
                    .into_iter()
                    .find(|pending| pending.message.command_id.0 == command)?
                    .message
                    .extra
                    .get("fanoutGroup")?
                    .as_str()
                    .map(str::to_owned)
            });
        runtime
    }

    /// The agent sign-in consent of the environment that serves the page at `origin`
    /// (`/connect-agent`), with the browser's own session.
    pub fn agent_consent(&self, origin: &str) -> crate::connection::agent_consent::AgentConsent<P> {
        crate::connection::agent_consent::AgentConsent::new(self.inner.platform.clone(), origin)
    }

    pub fn navigation(&self) -> crate::navigation::UrlClient<P> {
        self.inner.navigation.clone()
    }

    pub fn new_threads(&self) -> crate::navigation::new_thread::NewThreadRuntime<P> {
        crate::navigation::new_thread::NewThreadRuntime::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.new_threads.clone(),
        )
    }

    /// The hosted app origin links copied from this client point at; `None` is the default.
    pub fn set_hosted_app_url(&self, origin: Option<String>) {
        *self.inner.hosted_app_url.borrow_mut() = origin;
    }

    pub(crate) fn hosted_app_url(&self) -> Option<String> {
        self.inner.hosted_app_url.borrow().clone()
    }

    pub fn set_palette_settings_platform(
        &self,
        platform: crate::services::settings::search::SettingsSearchPlatform,
    ) {
        self.inner.palette_settings_platform.set(platform);
    }

    pub fn palette(&self) -> crate::navigation::palette_service::PaletteService<P> {
        let palette = crate::navigation::palette_service::PaletteService::new(
            self.clone(),
            self.inner.platform.clone(),
        );
        palette.set_hosted_app_url(self.hosted_app_url());
        palette.set_settings_platform(self.inner.palette_settings_platform.get());
        palette
    }

    pub fn add_project(&self) -> crate::navigation::project_flow::AddProjectSession<P> {
        let runtime = self.clone();
        crate::navigation::project_flow::AddProjectSession::new(
            self.clone(),
            self.inner.platform.clone(),
            Rc::new(move |future| {
                runtime.spawn(future);
            }),
        )
    }

    pub fn ignored_files(
        &self,
        project: crate::workspace::ProjectKey,
    ) -> crate::navigation::ignored_selection::IgnoredFilesSession<P> {
        crate::navigation::ignored_selection::IgnoredFilesSession::new(
            self.clone(),
            self.inner.platform.clone(),
            project,
        )
    }

    pub fn store(&self) -> &ClientStore {
        &self.inner.store
    }

    /// How this client names itself in the messages and threads it creates (web, mobile).
    pub fn creation_source(&self) -> OrchestrationV2CreationSource {
        self.inner.source.clone()
    }

    /// The workspace Files panel: tree, access, workspace target and file reads.
    pub fn project_files(&self) -> crate::workspace::project_files::ProjectFiles<P> {
        crate::workspace::project_files::ProjectFiles::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.project_files.clone(),
        )
    }

    pub fn git_panel(&self) -> crate::workspace::git_panel::GitPanel<P> {
        crate::workspace::git_panel::GitPanel::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.spawn.clone(),
            self.inner.git_panel.clone(),
        )
    }

    /// The right panel's diff view (DiffPanel.tsx), sharing the git panel's diff selection.
    pub fn diff_panel(&self) -> crate::workspace::diff_panel::DiffPanelService<P> {
        crate::workspace::diff_panel::DiffPanelService::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.git_panel.clone(),
        )
    }

    pub fn branch_selector(
        &self,
        key: &ThreadKey,
    ) -> crate::workspace::git_panel::branches::BranchSelectorLease<P> {
        self.git_panel().branch_selector(key)
    }

    pub fn editor_picker(
        &self,
        key: &ThreadKey,
    ) -> crate::workspace::git_panel::editors::EditorPicker<P> {
        self.git_panel().editor_picker(key)
    }

    pub fn project_scripts(
        &self,
        key: &ThreadKey,
    ) -> crate::workspace::git_panel::scripts::ProjectScripts<P> {
        self.git_panel().project_scripts(key)
    }

    pub fn thread_details(&self) -> crate::workspace::git_panel::GitPanel<P> {
        self.git_panel()
    }

    pub fn approval_services(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        crate::thread_views::thread_ops::ThreadOperations::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.thread_operations.clone(),
        )
    }

    pub fn plan_services(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    pub fn thread_actions(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    pub fn project_actions(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    pub fn thread_header(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    pub fn thread_metadata(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    pub fn timeline_rewind(&self) -> crate::thread_views::thread_ops::ThreadOperations<P> {
        self.approval_services()
    }

    /// The setup card of a thread's new worktree (useWorktreeSetup): snapshot, cancel, terminal.
    pub fn worktree_setup(&self) -> crate::thread_views::worktree_setup::WorktreeSetup<P> {
        crate::thread_views::worktree_setup::WorktreeSetup::new(
            self.clone(),
            self.inner.platform.clone(),
        )
    }

    /// Signed asset URLs (useAssetUrlState), shared by every reader of one resource.
    pub fn asset_urls(&self) -> crate::services::asset_urls::AssetUrls<P> {
        crate::services::asset_urls::AssetUrls::new(self.clone(), self.inner.platform.clone())
    }

    /// The thread sidebar's stored width (`chat_thread_sidebar_width`).
    pub fn sidebar_width(&self) -> crate::view_logic::shell::sidebar_width::SidebarWidth<P> {
        crate::view_logic::shell::sidebar_width::SidebarWidth::new(self.inner.platform.clone())
    }

    /// The sidebar shelves' expanded flags (`t3code:sidebar:{working,snoozed,settled}-expanded`).
    pub fn sidebar_shelves(&self) -> crate::view_logic::shell::sidebar_list::SidebarShelves<P> {
        crate::view_logic::shell::sidebar_list::SidebarShelves::new(self.inner.platform.clone())
    }

    /// The address this host would open for `raw` (`external_links::safe_external_url` for its
    /// surface), or `None` when the policy refuses it: what a UI link may carry as its `href`.
    pub fn external_link(&self, raw: &str) -> Option<String> {
        crate::persistence::external_links::safe_external_url(
            raw,
            self.inner.platform.external_url_surface(),
        )
    }

    /// Opens an ordinary link outside the app through the host's policy (`Platform::open_url`);
    /// a refused address is an error and nothing opens.
    pub fn open_external_url(
        &self,
        url: String,
    ) -> LocalBoxFuture<'static, Result<(), crate::platform::PlatformError>> {
        let platform = self.inner.platform.clone();
        async move { platform.open_url(url).await }.boxed_local()
    }

    /// Threads' terminals: tabs and groups, sessions, known sessions and commands.
    pub fn terminals(&self) -> crate::services::terminal_sessions::TerminalSessions<P> {
        crate::services::terminal_sessions::TerminalSessions::new(
            self.clone(),
            self.inner.platform.clone(),
            self.inner.terminals.clone(),
        )
    }

    /// Supervises every environment saved by an earlier run, in catalogue order, with its saved
    /// credential. Returns without waiting for any server: each one connects, or retries with
    /// backoff, in the background. A disabled environment is listed and left disconnected.
    pub fn restore(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                let registry = this.load_registry().await?;
                let reset_catalog = registry.reset_catalog();
                let saved: Vec<_> = registry
                    .entries()
                    .map(|registration| {
                        (
                            registration.id.clone(),
                            registration.label.clone(),
                            registration.enabled,
                        )
                    })
                    .collect();
                for (id, label, enabled) in saved {
                    if let Err(error) = this.start_saved(&id).await {
                        this.list(id.clone(), label, enabled);
                        this.fail(&id, session_failure(&error));
                    }
                }
                if !this.inner.restored.replace(true) {
                    this.notify();
                    this.follow_route_policy();
                    let notice = StorageNotice {
                        storage: this.inner.platform.storage_report(),
                        reset_catalog,
                        damaged: this.inner.damaged.borrow().iter().cloned().collect(),
                    };
                    // Saved until the UI takes it, with any an earlier launch never showed.
                    let notice =
                        crate::services::storage_notice::remember(&this.inner.platform, notice)
                            .await;
                    if notice != StorageNotice::default() {
                        this.inner.storage_notice.replace(Some(notice));
                    }
                }
                drop(_lease);
                this.refresh_relay().await;
                Ok(())
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    /// Saved data the first restore could not keep (a reset environment list, unreadable
    /// records, discarded credentials), once; `None` after it was taken or when nothing was lost.
    pub fn take_storage_notice(&self) -> Option<StorageNotice> {
        let notice = self.inner.storage_notice.take();
        if notice.is_some() {
            let platform = self.inner.platform.clone();
            (self.inner.spawn)(
                async move { crate::services::storage_notice::acknowledge(&platform).await }
                    .boxed_local(),
            );
        }
        notice
    }

    /// The route policy (`RoutePolicy::for_client`) once the first restore has read the saved
    /// environments; `None` before, when no route guard may act on a guess.
    pub fn route_policy(&self) -> Option<crate::navigation::RoutePolicy> {
        self.inner
            .restored
            .get()
            .then(|| crate::navigation::RoutePolicy {
                first_run: self.first_run().snapshot().gate.decision
                    == crate::view_logic::onboarding::FirstRunDecision::Wizard,
                ..crate::navigation::RoutePolicy::for_client(
                    !self.inner.environments.borrow().is_empty(),
                )
            })
    }

    /// Hands the platform the route policy now and on every change while the runtime lives, so
    /// the host's location snapshots carry it.
    fn follow_route_policy(&self) {
        let Some(mut last) = self.route_policy() else {
            return;
        };
        self.inner.platform.set_route_policy(last);
        let inner = Rc::downgrade(&self.inner);
        let mut changes = self.first_run().changes();
        (self.inner.spawn)(
            async move {
                while changes.next().await.is_some() {
                    let Some(this) = inner.upgrade().map(|inner| Self { inner }) else {
                        break;
                    };
                    if let Some(policy) = this.route_policy().filter(|policy| *policy != last) {
                        this.inner.platform.set_route_policy(policy);
                        last = policy;
                    }
                }
            }
            .boxed_local(),
        );
    }

    /// Pairing requests from links the OS hands the running app (mobile deep links), for the
    /// UI to confirm and pass to [`Self::pair`].
    pub fn pairing_links(&self) -> LocalBoxStream<'static, PairingInput> {
        self.inner
            .platform
            .events()
            .filter_map(|event| async move {
                match event {
                    crate::platform::PlatformEvent::OpenedLink(link) => {
                        crate::connection::pairing_link(&link)
                    }
                    _ => None,
                }
            })
            .boxed_local()
    }

    pub fn can_provision_ssh(&self) -> bool {
        self.inner.platform.can_provision_ssh()
    }

    pub fn can_import_browser_cookies(&self) -> bool {
        self.inner.platform.can_import_browser_cookies()
    }

    /// Launches T3 Code on an SSH host through the desktop (`Platform::ssh_provision`), saves it
    /// with the token it returns, then connects in the background through the tunnel the
    /// desktop keeps (`Platform::ssh_prepare`). Ports TypeScript's `registerSsh`.
    pub fn pair_ssh(
        &self,
        input: SshPairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>> {
        let this = self.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                let platform = this.inner.platform.clone();
                let prepared = prepare_ssh_registration(
                    &platform,
                    input.target,
                    input.label.as_deref(),
                    input.expected_environment.as_ref(),
                )
                .await?;
                let id = prepared.registration.id.clone();
                let mut registry = this
                    .load_registry()
                    .await
                    .map_err(|error| session_failure(&error))?;
                registry
                    .register_prepared(
                        &platform,
                        prepared,
                        false,
                        false,
                        NetworkStatus::Unknown,
                        Time::from_platform(&platform),
                    )
                    .await
                    .map_err(|error| session_failure(&error))?;
                this.start_saved(&id)
                    .await
                    .map_err(|error| session_failure(&error))?;
                Ok(id)
            }
            .boxed_local(),
            || {
                Err(ConnectionFailure::new(
                    crate::connection::FailureKind::Transport,
                    "the client stopped before pairing finished",
                ))
            },
        )
    }

    /// What relay discovery knows: the account's linked environments and their health. `None`
    /// without T3 Connect.
    pub fn relay_environments(&self) -> Option<RelayDiscoveryState> {
        Some(self.inner.relay.as_ref()?.discovery.snapshot())
    }

    /// Fires when [`Self::relay_environments`] may answer differently; never without T3 Connect.
    pub fn relay_changes(&self) -> LocalBoxStream<'static, ()> {
        match &self.inner.relay {
            Some(relay) => relay.discovery.changes().map(|_| ()).boxed_local(),
            None => futures::stream::pending().boxed_local(),
        }
    }

    /// Lists the signed-in account's environments again (discovery also refreshes when the
    /// host's credentials change).
    pub fn refresh_relay(&self) -> LocalBoxFuture<'static, ()> {
        let Some(discovery) = self
            .inner
            .relay
            .as_ref()
            .map(|relay| relay.discovery.clone())
        else {
            return futures::future::ready(()).boxed_local();
        };
        let platform = self.inner.platform.clone();
        async move {
            match platform.cloud_token().await {
                Ok(token) => {
                    discovery
                        .refresh(token.map(crate::authorization::Sensitive))
                        .await
                }
                Err(_) => discovery.refresh(None).await,
            }
        }
        .boxed_local()
    }

    /// The route to confirm before adding `environment`'s T3 Connect route, with the name it
    /// will be saved under.
    pub fn relay_route_review(&self, environment: &EnvironmentId) -> Option<RelayRouteReview> {
        let review = self
            .inner
            .relay
            .as_ref()?
            .discovery
            .route_review(environment)?;
        let saved_name = self
            .inner
            .environments
            .borrow()
            .iter()
            .find(|entry| &entry.id == environment)
            .and_then(|entry| keeps_saved_name(&entry.routes).then(|| entry.label.clone()));
        let mut review = review.with_saved_name(saved_name);
        review.binding = self.bind_action(environment, environment.clone()).ok();
        Some(review)
    }

    /// Saves the reviewed origins and connects through them. A directly paired environment
    /// keeps its existing name and routes when the relay is added as a fallback.
    pub fn add_reviewed_relay_environment(
        &self,
        review: RelayRouteReview,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        self.owned(
            async move {
                let Some(relay) = &this.inner.relay else {
                    return Err(ClientError::Unsupported("T3 Connect is not configured"));
                };
                let _lease = this.inner.registry.lock().await;
                let platform = this.inner.platform.clone();
                let mut registry = this.load_registry().await?;
                let environment = review.environment_id().clone();
                let identity = platform.cloud_identity().await;
                if let Some(binding) = &review.binding {
                    binding.check(&this, Some(&environment))?;
                }
                if this.relay_route_review(&environment).as_ref() != Some(&review)
                    || identity?.as_ref().map(|identity| &identity.account_id)
                        != Some(&review.account)
                {
                    return Err(ClientError::SessionChanged);
                }
                registry.approve_relay_origins(environment.clone(), review.origins.clone());
                relay.discovery.forget_observed_origins(&environment);
                let label = registry
                    .get(&environment)
                    .map(|handle| handle.registration())
                    .filter(|saved| keeps_saved_name(&saved.routes))
                    .map_or_else(
                        || review.as_listed().label().to_owned(),
                        |saved| saved.label.clone(),
                    );
                registry.register(
                    EnvironmentRegistration {
                        id: environment.clone(),
                        label,
                        routes: vec![Route {
                            id: RELAY_ROUTE_ID.into(),
                            environment: environment.clone(),
                            mode: ConnectionMode::Relay,
                            http_base: review.origins.http_origin,
                            ws_base: review.origins.socket_origin,
                        }],
                        enabled: true,
                    },
                    false,
                    NetworkStatus::Unknown,
                    Time::from_platform(&platform),
                )?;
                registry.save(&platform).await?;
                this.start_saved(&environment).await
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    /// After signing out of T3 Connect: drops every relay route. An environment reachable only
    /// through the relay is removed as [`Self::remove`] does; one with direct routes keeps them
    /// and reconnects over them. Ports TypeScript's `removeRelayEnvironments`.
    fn remove_relay_environments(&self) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                let platform = this.inner.platform.clone();
                let mut registry = this.load_registry().await?;
                let relayed: Vec<_> = registry
                    .entries()
                    .filter(|registration| {
                        registration
                            .routes
                            .iter()
                            .any(|route| route.mode == ConnectionMode::Relay)
                    })
                    .map(|registration| {
                        let only_relay = crate::connection::routes_after_removing(
                            &registration.routes,
                            RELAY_ROUTE_ID,
                        )
                        .is_empty();
                        (registration.id.clone(), only_relay)
                    })
                    .collect();
                // Drop the relay routes of environments that keep a direct route and save that
                // first: each removal below loads and saves the catalog itself, which would leave
                // this registry's copy stale.
                let (only_relay, kept): (Vec<_>, Vec<_>) =
                    relayed.into_iter().partition(|(_, only_route)| *only_route);
                for (environment, _) in &kept {
                    registry.remove_route(
                        environment,
                        RELAY_ROUTE_ID,
                        Time::from_platform(&platform),
                    )?;
                }
                if !kept.is_empty() {
                    registry.save(&platform).await?;
                }
                for (environment, _) in only_relay {
                    this.remove_locked(&environment).await?;
                }
                for (environment, _) in kept {
                    this.start_saved(&environment).await?;
                }
                Ok(())
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    /// What failed on the way to `environment`, as Settings shows it, or `None` while it is
    /// connected, off, or has not failed. Ports the web's `useConnectionDiagnosis`: the relay's
    /// health counts only when the relay is the environment's one route.
    pub fn diagnosis(
        &self,
        environment: &EnvironmentId,
        client_version: Option<&str>,
    ) -> Option<ConnectionDiagnosis> {
        let entry = self
            .environments()
            .into_iter()
            .find(|entry| &entry.id == environment)?;
        self.diagnosis_for_entry(entry, client_version)
    }

    fn diagnosis_for_entry(
        &self,
        entry: EnvironmentEntry,
        client_version: Option<&str>,
    ) -> Option<ConnectionDiagnosis> {
        let environment = &entry.id;
        if !entry.state.desired || entry.state.phase == Phase::Connected {
            return None;
        }
        let relay_only =
            matches!(entry.routes.as_slice(), [route] if route.mode == ConnectionMode::Relay);
        let relay_status = relay_only
            .then(|| self.relay_environments())
            .flatten()
            .and_then(|state| state.environments.get(environment)?.status.clone());
        let server_version = self
            .inner
            .store
            .snapshot()
            .environments
            .get(environment)
            .and_then(|state| state.config.as_ref())
            .map(|config| config.environment.server_version.0.clone());
        present_connection_diagnosis(DiagnosisInput {
            host_label: &entry.label,
            state: &entry.state,
            via: if relay_only {
                ConnectionVia::Relay
            } else {
                ConnectionVia::Direct
            },
            relay_status: relay_status.as_ref(),
            client_version,
            server_version: server_version.as_deref(),
        })
    }

    /// Pairs with the server the user described and saves it, then connects in the background.
    /// The address and the expected environment are checked before the one-time code is spent,
    /// and a server that needs an update is still saved so it can be updated from here
    /// (`connection::prepare_pairing_registration`, as TypeScript's onboarding).
    pub fn pair(
        &self,
        input: PairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>> {
        let this = self.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                let platform = this.inner.platform.clone();
                let mut registry = this
                    .load_registry()
                    .await
                    .map_err(|error| session_failure(&error))?;
                let prepared = prepare_pairing_registration(&platform, &input, |route| {
                    registry.assert_known_address(route)
                })
                .await?;
                let id = prepared.registration.id.clone();
                registry
                    .register_prepared(
                        &platform,
                        prepared,
                        input.expected_environment.is_none(),
                        true,
                        NetworkStatus::Unknown,
                        Time::from_platform(&platform),
                    )
                    .await
                    .map_err(|error| session_failure(&error))?;
                this.start_saved(&id)
                    .await
                    .map_err(|error| session_failure(&error))?;
                Ok(id)
            }
            .boxed_local(),
            || {
                Err(ConnectionFailure::new(
                    crate::connection::FailureKind::Transport,
                    "the client stopped before pairing finished",
                ))
            },
        )
    }

    /// Asks `environment` to connect again now. A connection whose supervisor stopped on an
    /// error is started afresh from the saved registration.
    pub fn reconnect(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        let environment = environment.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                if let Some(client) = this.client(&environment)
                    && client.reconnect().is_ok()
                {
                    return Ok(());
                }
                if this.load_registry().await?.get(&environment).is_none() {
                    return Err(ClientError::EnvironmentMismatch);
                }
                this.start_saved(&environment).await
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    /// Runs a change of several steps on the runtime's own spawner and returns a future that
    /// only observes it, so a caller dropped part-way (its screen disposed, a navigation, a
    /// closing window, an app sent to the background) cannot leave it half done: a removal
    /// stopped at the driver's end left the environment's config and session in the store.
    /// `stopped` answers if the runtime itself stops first.
    pub(crate) fn owned<T: 'static>(
        &self,
        work: LocalBoxFuture<'static, T>,
        stopped: fn() -> T,
    ) -> LocalBoxFuture<'static, T> {
        let (done, result) = futures::channel::oneshot::channel();
        (self.inner.spawn)(
            async move {
                let _ = done.send(work.await);
            }
            .boxed_local(),
        );
        async move { result.await.unwrap_or_else(|_| stopped()) }.boxed_local()
    }

    /// Disconnects `environment`, ends its follows and delivery, removes its saved
    /// registration and credentials, and drops its data from the store.
    pub fn remove(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let this = self.clone();
        let environment = environment.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                this.remove_locked(&environment).await
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    /// The saved environments, in catalogue order.
    pub fn environments(&self) -> Vec<EnvironmentEntry> {
        self.environment_entries(false)
    }

    pub(crate) fn enabled_environments(&self) -> Vec<EnvironmentEntry> {
        self.environment_entries(true)
    }

    fn environment_entries(&self, enabled_only: bool) -> Vec<EnvironmentEntry> {
        self.inner
            .environments
            .borrow()
            .iter()
            .filter(|entry| !enabled_only || entry.enabled)
            .map(|entry| EnvironmentEntry {
                id: entry.id.clone(),
                label: entry.label.clone(),
                state: match (&entry.client, &entry.failure) {
                    (Some(client), _) => client.state(),
                    (None, failure) => ConnectionState {
                        phase: Phase::Blocked,
                        desired: entry.enabled,
                        last_failure: failure.clone(),
                        ..ConnectionState::default()
                    },
                },
                routes: entry.routes.clone(),
                damaged: self.inner.damaged.borrow().contains(&entry.id),
            })
            .collect()
    }

    /// Fires whenever [`Self::environments`] may answer differently: the list changed or an
    /// environment's connection state changed. Coalesces; read `environments` on each item.
    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = mpsc::unbounded();
        self.inner.listeners.borrow_mut().push(sender);
        let connections = self
            .inner
            .store
            .subscribe()
            .filter_map(|change| async move {
                change
                    .scopes
                    .iter()
                    .any(|scope| matches!(scope, Scope::All | Scope::Environment(_)))
                    .then_some(())
            });
        futures::stream::select(receiver, connections).boxed_local()
    }

    /// Follows a thread while a screen shows it: snapshot, then live events, on every session of
    /// its environment. Opens are counted; [`Self::close_thread`] undoes one.
    pub fn open_thread(&self, key: &ThreadKey) {
        let lease = {
            let mut threads = self.inner.threads.borrow_mut();
            let entry = threads.entry(key.clone()).or_insert((0, None));
            entry.0 += 1;
            if entry.0 > 1 {
                return;
            }
            self.client(&key.environment)
                .map(|client| client.open_thread(key.thread.clone()))
        };
        if let Some(lease) = lease
            && let Some(entry) = self.inner.threads.borrow_mut().get_mut(key)
        {
            entry.1 = Some(lease);
        }
    }

    /// Stops following a thread no screen shows. Its projection stays readable in the store.
    pub fn close_thread(&self, key: &ThreadKey) {
        let released = {
            let mut threads = self.inner.threads.borrow_mut();
            match threads.get_mut(key) {
                Some(entry) if entry.0 > 1 => {
                    entry.0 -= 1;
                    None
                }
                Some(_) => threads.remove(key),
                None => None,
            }
        };
        drop(released);
    }

    /// Sends a user message as a new turn on `key`, through the durable outbox. Accepted means
    /// written to the outbox; delivery and its outcome follow in the store and `SendService`.
    pub fn send_message(
        &self,
        key: &ThreadKey,
        text: String,
    ) -> LocalBoxFuture<'static, Result<(), SendError>> {
        let key = key.clone();
        let service = self
            .inner
            .environments
            .borrow()
            .iter()
            .find(|entry| entry.id == key.environment)
            .filter(|entry| {
                entry
                    .client
                    .as_ref()
                    .is_some_and(|client| client.session().is_some())
            })
            .and_then(|entry| entry.send.clone());
        async move {
            if text.trim().is_empty() {
                return Err(SendError::Rejected("Enter a message.".into()));
            }
            let service = service.ok_or(SendError::Disconnected)?;
            match service.send_message(&key, text).await {
                Ok(_) => Ok(()),
                Err(ClientError::Disconnected) => Err(SendError::Disconnected),
                Err(error) => Err(SendError::Rejected(error.to_string())),
            }
        }
        .boxed_local()
    }

    /// The message delivery for `environment`, for pending messages and their states.
    pub fn messages(&self, environment: &EnvironmentId) -> Option<SendService<P, SessionEndpoint>> {
        self.inner
            .environments
            .borrow()
            .iter()
            .find(|entry| &entry.id == environment)
            .and_then(|entry| entry.send.clone())
    }

    /// The connected client for `environment`, for services that need its guarded session.
    pub fn client(&self, environment: &EnvironmentId) -> Option<ConnectedClient> {
        self.inner
            .environments
            .borrow()
            .iter()
            .find(|entry| &entry.id == environment)
            .and_then(|entry| entry.client.clone())
    }

    /// A server query for `environment` as a resource screens read. Every lease of the same
    /// method and input shares one driver, which runs while any lease is held: it waits for a
    /// session, re-runs on each new session, and follows the policy's staleness and refresh.
    pub fn query<M>(
        &self,
        environment: &EnvironmentId,
        input: M::Input,
        policy: ResourcePolicy,
    ) -> QueryLease<M::Output>
    where
        M: RpcMethod + 'static,
        M::Input: Clone + serde::Serialize,
        M::Output: PartialEq + serde::Serialize + 'static,
    {
        self.query_scoped::<M>(environment, input, policy, None)
    }

    pub(crate) fn query_scoped<M>(
        &self,
        environment: &EnvironmentId,
        input: M::Input,
        policy: ResourcePolicy,
        scope: Option<&str>,
    ) -> QueryLease<M::Output>
    where
        M: RpcMethod + 'static,
        M::Input: Clone + serde::Serialize,
        M::Output: PartialEq + serde::Serialize + 'static,
    {
        let mut identity = query_identity::<M>(environment, &input);
        if let Some(scope) = scope {
            identity.push('\0');
            identity.push_str(scope);
        }
        self.share_query_by_identity(identity, policy, |resource| {
            let connections = self.query_connections(environment);
            let platform = self.inner.platform.clone();
            let target = environment.clone();
            async move {
                let _ = drive_query::<M, SessionEndpoint, P>(
                    &resource,
                    &platform,
                    target,
                    connections,
                    input,
                    None,
                    |_| {},
                )
                .await;
                resource.close();
            }
            .boxed_local()
        })
    }

    fn share_query<M: RpcMethod>(
        &self,
        environment: &EnvironmentId,
        input: &M::Input,
        policy: ResourcePolicy,
        drive: impl FnOnce(Rc<Resource<M::Output>>) -> LocalBoxFuture<'static, ()>,
    ) -> QueryLease<M::Output>
    where
        M::Output: 'static,
    {
        self.share_query_by_identity(query_identity::<M>(environment, input), policy, drive)
    }

    fn share_query_by_identity<T: 'static>(
        &self,
        identity: String,
        policy: ResourcePolicy,
        drive: impl FnOnce(Rc<Resource<T>>) -> LocalBoxFuture<'static, ()>,
    ) -> QueryLease<T> {
        if let Some(lease) = self.mounted_query(&identity) {
            return lease;
        }
        let resource = Rc::new(Resource::new(policy, Generation(0)));
        let driver = drive(resource.clone());
        let shared = Rc::new(QueryShared {
            resource,
            driver: self.spawn(driver),
        });
        let erased: Rc<dyn std::any::Any> = shared.clone();
        let mut queries = self.inner.queries.borrow_mut();
        queries.retain(|_, query| query.strong_count() > 0);
        queries.insert(identity, Rc::downgrade(&erased));
        QueryLease { shared }
    }

    fn mounted_query<T: 'static>(&self, identity: &str) -> Option<QueryLease<T>> {
        let shared = self
            .inner
            .queries
            .borrow()
            .get(identity)?
            .upgrade()?
            .downcast::<QueryShared<T>>()
            .ok()?;
        Some(QueryLease { shared })
    }

    /// Outstanding slow acknowledgements across the client's active environments.
    pub fn slow_rpc_requests(
        &self,
    ) -> LocalBoxStream<'static, Vec<crate::view_logic::shell::request_latency::SlowRequest>> {
        self.inner
            .rpc_activity
            .slow_requests(self.inner.platform.clone())
    }

    /// Successful interactive prompt RPCs issued by this client, with the environment that accepted them.
    pub fn prompt_sends(&self) -> LocalBoxStream<'static, EnvironmentId> {
        self.inner.rpc_activity.prompt_sends()
    }

    /// The diff of a thread's turns, `orchestration.getTurnDiff`.
    pub fn turn_diff(
        &self,
        key: &ThreadKey,
        from_turn_count: u64,
        to_turn_count: u64,
        ignore_whitespace: bool,
    ) -> QueryLease<t3_contracts::checkpoint_diff::OrchestrationGetFullThreadDiffResult> {
        self.query::<t3_contracts::rpc::WsOrchestrationV2GetTurnDiffRpc>(
            &key.environment,
            t3_contracts::checkpoint_diff::OrchestrationGetTurnDiffInput {
                from_turn_count,
                to_turn_count,
                thread_id: key.thread.clone(),
                ignore_whitespace: Some(ignore_whitespace),
            },
            ResourcePolicy::default(),
        )
    }

    /// The environment's connection as query drivers read it: the current state first, then
    /// each change of phase, failure or session, with one endpoint object per session.
    /// Whether `environment`'s server streams command output (its config's
    /// `commandOutputStreaming`); open a [`Self::command_output`] lease only when it does.
    pub fn command_output_streaming(&self, environment: &EnvironmentId) -> bool {
        self.inner
            .store
            .snapshot()
            .environments
            .get(environment)
            .and_then(|state| state.config.as_ref())
            .is_some_and(|config| {
                config.environment.capabilities.command_output_streaming == Some(true)
            })
    }

    /// The output of one command row while the row is open: streamed while the command runs,
    /// then final. Readers of one row share one subscription, which ends with the last lease
    /// or once the command settles; a settled command's output is kept for five minutes after
    /// its last reader leaves, so reopening the row does not fetch it again.
    pub fn command_output(
        &self,
        key: &ThreadKey,
        item: &t3_contracts::base_schemas::TurnItemId,
    ) -> CommandOutputLease {
        let identity = format!("{}\u{0}{}\u{0}{}", key.environment.0, key.thread.0, item.0);
        let live = self
            .inner
            .command_outputs
            .borrow()
            .get(&identity)
            .and_then(std::rc::Weak::upgrade);
        if let Some(shared) = live {
            return CommandOutputLease { shared };
        }
        let now = self.inner.platform.monotonic_ms();
        let settled = {
            let mut settled = self.inner.settled_outputs.borrow_mut();
            settled.retain(|_, (_, until)| *until > now);
            settled.get(&identity).map(|(cell, _)| cell.clone())
        };
        let platform = self.inner.platform.clone();
        let (cell, driver) = match settled {
            Some(cell) => (cell, None),
            None => {
                let cell = Rc::new(CommandOutputCell::default());
                let input =
                    t3_contracts::orchestration_v2::OrchestrationV2SubscribeCommandOutputInput {
                        thread_id: key.thread.clone(),
                        item_id: item.clone(),
                    };
                let sessions = self
                    .query_connections(&key.environment)
                    .map(|connection| connection.session)
                    .boxed_local();
                let driven = cell.clone();
                let environment = key.environment.clone();
                let host = self.inner.platform.clone();
                let driver = self.spawn(
                    async move {
                        type Method = t3_contracts::rpc::WsOrchestrationV2SubscribeCommandOutputRpc;
                        // A stream that ends or fails to decode on a healthy socket resubscribes
                        // with the shared bounded retry (WP5), as TypeScript's subscriptions do.
                        let frames = EnvironmentStream::recovering(
                            environment,
                            sessions,
                            &host,
                            <Method as RpcMethod>::NAME,
                            move |session| session.endpoint.subscribe::<Method>(input.clone()),
                        );
                        drive_command_output(driven, frames).await;
                    }
                    .boxed_local(),
                );
                (cell, Some(driver))
            }
        };
        let shared = Rc::new(CommandOutputShared {
            cell,
            driver,
            cache: Some(SettledCache {
                identity: identity.clone(),
                cells: self.inner.settled_outputs.clone(),
                now: Rc::new(move || platform.monotonic_ms()),
            }),
        });
        let mut outputs = self.inner.command_outputs.borrow_mut();
        outputs.retain(|_, output| output.strong_count() > 0);
        outputs.insert(identity, Rc::downgrade(&shared));
        CommandOutputLease { shared }
    }

    pub(crate) fn query_connections(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxStream<'static, QueryConnection<SessionEndpoint>> {
        let runtime = Rc::downgrade(&self.inner);
        let environment = environment.clone();
        let changes = self.inner.store.subscribe_environment(&environment);
        let mut last: Option<(QueryConnectionPhase, Option<String>, Option<Generation>)> = None;
        let mut session: Option<ServiceSession<SessionEndpoint>> = None;
        changes
            .filter_map(move |_| {
                let client = runtime.upgrade().and_then(|inner| {
                    inner
                        .environments
                        .borrow()
                        .iter()
                        .find(|entry| entry.id == environment)
                        .and_then(|entry| entry.client.clone())
                });
                let state = client
                    .as_ref()
                    .map(ConnectedClient::state)
                    .unwrap_or_default();
                let live = client.as_ref().and_then(|client| {
                    Some((
                        client.session()?,
                        client.store().session_generation(&environment)?,
                    ))
                });
                let generation = live.as_ref().map(|(_, generation)| *generation);
                if session.as_ref().map(|session| session.identity.generation) != generation {
                    session = live.map(|(endpoint, generation)| ServiceSession {
                        identity: crate::environment::SessionIdentity {
                            environment: environment.clone(),
                            generation,
                            account: None,
                            dpop_thumbprint: None,
                        },
                        endpoint: Rc::new(endpoint),
                    });
                }
                let phase = match state.phase {
                    Phase::Available => QueryConnectionPhase::Available,
                    Phase::Offline => QueryConnectionPhase::Offline,
                    Phase::Connecting => QueryConnectionPhase::Connecting,
                    Phase::Backoff => QueryConnectionPhase::Backoff,
                    Phase::Connected => QueryConnectionPhase::Connected,
                    Phase::Blocked => QueryConnectionPhase::Blocked,
                };
                let failure = state.last_failure.map(|failure| failure.detail);
                let next = (phase, failure.clone(), generation);
                let changed = last.as_ref() != Some(&next);
                last = Some(next);
                let connection = changed.then(|| QueryConnection {
                    phase,
                    failure,
                    session: session.clone(),
                });
                async move { connection }
            })
            .boxed_local()
    }

    /// The thread's messages this client has not seen projected yet: queued, sending, waiting
    /// to retry (with the reason), and refused (`SendState::Restored`, with the server's reason)
    /// until [`Self::dismiss_message`]. Empty when the environment has no delivery.
    pub fn pending_messages(&self, key: &ThreadKey) -> Vec<PendingMessage> {
        self.messages(&key.environment)
            .map(|send| send.pending_messages(key))
            .unwrap_or_default()
    }

    /// Fires when any environment's pending messages may have changed, and when an
    /// environment's delivery starts or ends. Coalesce, then read `pending_messages`.
    pub fn message_changes(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = mpsc::unbounded();
        self.inner.message_listeners.borrow_mut().push(sender);
        receiver.boxed_local()
    }

    /// Stops showing a refused message; its text stays in the thread's draft.
    pub fn dismiss_message(&self, key: &ThreadKey, id: &t3_contracts::base_schemas::MessageId) {
        if let Some(send) = self.messages(&key.environment) {
            send.dismiss_message(id);
        }
    }

    /// The draft a refused message of `key` was restored into, for the composer.
    /// Why `environment`'s delivery is stalled (its saved messages could not be read or
    /// written), while it waits to try again.
    pub fn delivery_problem(&self, environment: &EnvironmentId) -> Option<String> {
        self.messages(environment)?.delivery_problem()
    }

    pub fn draft_text(&self, key: &ThreadKey) -> Option<String> {
        self.messages(&key.environment)?.draft_text(key)
    }

    fn notify_messages(&self) {
        notify_all(&self.inner.message_listeners);
    }

    fn notify(&self) {
        self.inner
            .listeners
            .borrow_mut()
            .retain(|listener| listener.unbounded_send(()).is_ok());
    }

    /// The saved catalog, bound to the shared authorization so a removal forgets the
    /// environment's sessions and a later registration allows it again.
    async fn load_registry(&self) -> Result<EnvironmentRegistry<SessionEndpoint>, ClientError> {
        let platform = &self.inner.platform;
        let mut registry = EnvironmentRegistry::load(
            platform,
            NetworkStatus::Unknown,
            Time::from_platform(platform),
        )
        .await?;
        registry.bind_authorization(self.inner.authorization.clone());
        Ok(registry)
    }

    /// Saves the direct addresses an environment announces, under the registry lease so it
    /// cannot race a pairing or a removal. Weak, so a running driver does not keep the client
    /// alive. A failure keeps the routes as they were, as TypeScript logs and goes on.
    fn route_learner(&self) -> LearnRoutes {
        let inner = Rc::downgrade(&self.inner);
        Rc::new(move |environment, active_route, reported| {
            let inner = inner.clone();
            async move {
                let this = Self {
                    inner: inner.upgrade()?,
                };
                let _lease = this.inner.registry.lock().await;
                // Plain HTTP is unusable from an HTTPS page (mixed content), as in TypeScript.
                let https_page = this
                    .inner
                    .platform
                    .app_url()
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|url| url.to_ascii_lowercase().starts_with("https:"));
                let mut registry = this.load_registry().await.ok()?;
                let routes = registry
                    .learn_routes(
                        &this.inner.platform,
                        &environment,
                        &active_route,
                        &reported,
                        !https_page,
                    )
                    .await
                    .ok()
                    .flatten()?;
                if let Some(entry) = this
                    .inner
                    .environments
                    .borrow_mut()
                    .iter_mut()
                    .find(|e| e.id == environment)
                {
                    entry.routes.clone_from(&routes);
                }
                this.notify();
                Some(routes)
            }
            .boxed_local()
        })
    }

    /// Starts again each environment with a relay route that was started while the host's
    /// identity could not be read, now that it can be.
    async fn restart_without_identity(&self) {
        let pending = self.inner.authorization.take_identity_pending();
        if pending.is_empty() {
            return;
        }
        let this = self.clone();
        self.owned(
            async move {
                let _lease = this.inner.registry.lock().await;
                for id in pending {
                    let Ok(registry) = this.load_registry().await else {
                        continue;
                    };
                    let Some((label, enabled)) = registry.get(&id).map(|handle| {
                        (
                            handle.registration().label.clone(),
                            handle.registration().enabled,
                        )
                    }) else {
                        continue;
                    };
                    if let Err(error) = this.start_saved(&id).await {
                        this.list(id.clone(), label, enabled);
                        this.fail(&id, session_failure(&error));
                    }
                }
            }
            .boxed_local(),
            || (),
        )
        .await;
    }

    /// Starts supervising a saved environment and lists it; the caller holds the registry lease.
    async fn start_saved(&self, id: &EnvironmentId) -> Result<(), ClientError> {
        let registry = self.load_registry().await?;
        let Some(registration) = registry.get(id).map(|handle| handle.registration().clone())
        else {
            return Ok(());
        };
        if registry.is_damaged(id) {
            self.inner.damaged.borrow_mut().insert(id.clone());
        } else {
            self.inner.damaged.borrow_mut().remove(id);
        }
        let (client, driver) = supervise_saved_observed(
            self.inner.platform.clone(),
            self.inner.store.clone(),
            self.inner.authorization.clone(),
            id,
            Some(self.route_learner()),
            Some(self.inner.rpc_activity.clone()),
        )
        .await?;
        self.attach(
            client,
            driver,
            registration.label,
            registration.routes,
            registration.enabled,
        );
        Ok(())
    }

    /// Disconnects and forgets `environment`: follows, delivery, saved registration and
    /// credentials, queued messages, store data, and a managed SSH backend. The caller holds
    /// the registry lease.
    async fn remove_locked(&self, environment: &EnvironmentId) -> Result<(), ClientError> {
        self.inner.damaged.borrow_mut().remove(environment);
        self.inner
            .threads
            .borrow_mut()
            .retain(|key, _| &key.environment != environment);
        let removed = {
            let mut environments = self.inner.environments.borrow_mut();
            environments
                .iter()
                .position(|entry| &entry.id == environment)
                .map(|index| environments.remove(index))
        };
        self.inner
            .pending_outdated_updates
            .borrow_mut()
            .remove(environment);
        self.inner.composer_updates.remove_environment(environment);
        // The driver publishes its last connection state while it stops; clear the store after.
        if let Some(finished) = removed.and_then(shut_down) {
            let _ = finished.await;
        }
        self.inner.commands.remove_environment(environment);
        self.inner.store.remove_environment(environment);
        self.inner.thread_operations.forget_environment(environment);
        self.notify();
        self.notify_messages();
        let platform = self.inner.platform.clone();
        let mut registry = self.load_registry().await?;
        let mut ssh_targets = Vec::new();
        let mut secrets = Vec::new();
        let mut connections = Vec::new();
        if let Some(handle) = registry.get(environment) {
            let stores = ConnectionStores::new(Rc::new(platform.clone()));
            for route in handle.registration().routes.clone() {
                // The relay route's id is the shared word "relay", not an identifier.
                if route.mode != ConnectionMode::Relay {
                    connections.push(route.id.clone());
                }
                if let Ok(Some(credential)) = stores.credential(environment, &route.id).await {
                    secrets.push(credential.token().expose().clone());
                }
                if route.mode == ConnectionMode::Ssh
                    && let Ok(Some(ConnectionProfile::Ssh { target, .. })) =
                        stores.profile(environment, &route.id).await
                {
                    ssh_targets.push(target);
                }
            }
            registry.remove(environment, Time::from_platform(&platform))?;
            registry.save(&platform).await?;
        }
        // The supervisor owned only the session; the SSH backend and its tunnel outlive it.
        // TypeScript logs and ignores a failed teardown, and so does this.
        for target in ssh_targets {
            let _ = platform.ssh_disconnect(target).await;
        }
        crate::persistence::purge_environment_copies(
            &platform,
            environment,
            &connections,
            &secrets,
        )
        .await
        .map_err(|_| ClientError::InvalidPayload("could not purge imported copies".into()))?;
        // A later pairing of the same server must not deliver what was queued for this one.
        SendService::<P, SessionEndpoint>::forget_saved(Rc::new(platform), environment).await
    }

    /// The supervisor ended on an error, not a disconnect: show it as blocked with that error
    /// until [`Self::reconnect`] starts a new one.
    fn stopped(&self, environment: &EnvironmentId, serial: u64, failure: ConnectionFailure) {
        let state = self
            .client(environment)
            .filter(|client| client.serial() == serial)
            .map(|client| client.state());
        if let Some(state) = state {
            self.inner.store.publish_connection(
                environment,
                serial,
                ConnectionState {
                    phase: Phase::Blocked,
                    last_failure: Some(failure),
                    retry_at: None,
                    ..state
                },
            );
        }
    }

    fn list(&self, id: EnvironmentId, label: String, enabled: bool) {
        let mut environments = self.inner.environments.borrow_mut();
        if let Some(existing) = environments.iter_mut().find(|entry| entry.id == id) {
            existing.enabled = enabled;
        } else {
            environments.push(Environment {
                enabled,
                id,
                label,
                routes: Vec::new(),
                client: None,
                send: None,
                failure: None,
                tasks: Vec::new(),
                finished: None,
            });
        }
        drop(environments);
        self.notify();
    }

    fn fail(&self, id: &EnvironmentId, failure: ConnectionFailure) {
        if let Some(entry) = self
            .inner
            .environments
            .borrow_mut()
            .iter_mut()
            .find(|entry| &entry.id == id)
        {
            entry.failure = Some(failure);
        }
        self.notify();
    }

    pub(crate) fn spawn(&self, future: LocalBoxFuture<'static, ()>) -> AbortHandle {
        let (abort, registration) = AbortHandle::new_pair();
        (self.inner.spawn)(
            Abortable::new(future, registration)
                .map(|_| ())
                .boxed_local(),
        );
        abort
    }

    /// Installs a connected environment: its driver, its message delivery and the binding of
    /// delivery to each new session, and the leases of threads already open on it.
    fn attach(
        &self,
        client: ConnectedClient,
        driver: ConnectionTask,
        label: String,
        routes: Vec<Route>,
        enabled: bool,
    ) {
        let id = client.environment().clone();
        let (done, finished) = futures::channel::oneshot::channel();
        let runtime = Rc::downgrade(&self.inner);
        let (environment, serial) = (id.clone(), client.serial());
        (self.inner.spawn)(
            async move {
                if let Err(error) = driver.await
                    && let Some(inner) = runtime.upgrade()
                {
                    ClientRuntime { inner }.stopped(&environment, serial, session_failure(&error));
                }
                let _ = done.send(());
            }
            .boxed_local(),
        );
        let send = SendService::new(
            id.clone(),
            Rc::new(self.inner.platform.clone()),
            self.inner.store.clone(),
            self.inner.source.clone(),
        );
        send.attach_web_drafts(self.composer_drafts());
        send.attach_background_spawner(self.inner.spawn.clone());
        let delivery = send.run();
        let mut message_changes = send.changes();
        let message_listeners = self.inner.message_listeners.clone();
        let (recovery_platform, recovery_environment) = (self.inner.platform.clone(), id.clone());
        let tasks = vec![
            self.follow_welcome(&id),
            self.spawn(
                async move {
                    crate::thread_views::thread_ops::actions::recover_saved_actions(
                        &recovery_platform,
                        &recovery_environment,
                    )
                    .await;
                }
                .boxed_local(),
            ),
            self.spawn(crate::preview::settings::follow_profile_reports(
                client.clone(),
                self.composer_preferences(),
            )),
            self.spawn(
                async move {
                    while message_changes.next().await.is_some() {
                        notify_all(&message_listeners);
                    }
                }
                .boxed_local(),
            ),
            self.spawn(
                async move {
                    let _ = delivery.await;
                }
                .boxed_local(),
            ),
            self.spawn(bind_sessions(
                self.inner.store.clone(),
                client.clone(),
                send.clone(),
                self.inner.commands.clone(),
            )),
        ];
        let replaced = {
            let mut environments = self.inner.environments.borrow_mut();
            let entry = Environment {
                enabled,
                id: id.clone(),
                label,
                routes,
                client: Some(client.clone()),
                send: Some(send),
                failure: None,
                tasks,
                finished: Some(finished),
            };
            match environments.iter_mut().find(|entry| entry.id == id) {
                Some(existing) => Some(std::mem::replace(existing, entry)),
                None => {
                    environments.push(entry);
                    None
                }
            }
        };
        if let Some(replaced) = replaced {
            drop(shut_down(replaced));
        }
        for (key, (_, lease)) in self.inner.threads.borrow_mut().iter_mut() {
            if key.environment == id {
                *lease = Some(client.open_thread(key.thread.clone()));
            }
        }
        self.notify();
        self.notify_messages();
    }
}

fn notify_all(listeners: &RefCell<Vec<mpsc::UnboundedSender<()>>>) {
    listeners
        .borrow_mut()
        .retain(|listener| listener.unbounded_send(()).is_ok());
}

/// Binds command scheduling and message delivery to each session of `client`.
/// Uploads go to that session's own HTTP address, whatever the route (TypeScript resolves them
/// against the prepared connection at transfer time).
fn bind_sessions<P: Platform + 'static>(
    store: ClientStore,
    client: ConnectedClient,
    send: SendService<P, SessionEndpoint>,
    commands: Services,
) -> LocalBoxFuture<'static, ()> {
    // Holds the client until the composition root aborts this task (removal, replacement, drop).
    async move {
        let mut changes = store.subscribe_environment(client.environment());
        let mut bound: Option<Generation> = None;
        while changes.next().await.is_some() {
            let environment = client.environment().clone();
            let current = store
                .snapshot()
                .environments
                .get(&environment)
                .and_then(|state| Some((state.session, state.config.clone()?, client.session()?)));
            match current {
                Some((generation, config, endpoint)) if bound != Some(generation) => {
                    commands.ensure_session(&environment, generation);
                    let connected = match client.http_base_url().filter(|base| !base.is_empty()) {
                        Some(base) => send.connect_with_upload_base(
                            generation,
                            Rc::new(endpoint),
                            config,
                            &base,
                        ),
                        None => send.connect(generation, Rc::new(endpoint), config),
                    };
                    if connected.is_ok() {
                        bound = Some(generation);
                    }
                }
                None if bound.is_some() => {
                    commands.disconnect(&environment);
                    send.disconnect();
                    bound = None;
                }
                _ => {}
            }
        }
    }
    .boxed_local()
}

pub use crate::services::command_output::CommandOutputLease;

fn query_identity<M: RpcMethod>(environment: &EnvironmentId, input: &M::Input) -> String {
    format!(
        "{}\u{0}{}\u{0}{}",
        environment.0,
        M::NAME,
        serde_json::to_string(input).unwrap_or_default()
    )
}

struct QueryShared<T> {
    resource: Rc<Resource<T>>,
    driver: AbortHandle,
}

impl<T> Drop for QueryShared<T> {
    fn drop(&mut self) {
        self.driver.abort();
        self.resource.close();
    }
}

/// Keeps a query's driver running while held; read the value through [`QueryLease::resource`].
#[must_use = "the query runs only while its lease is held"]
pub struct QueryLease<T: 'static> {
    shared: Rc<QueryShared<T>>,
}

impl<T: 'static> Clone for QueryLease<T> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T: 'static> QueryLease<T> {
    pub fn resource(&self) -> &Rc<Resource<T>> {
        &self.shared.resource
    }
}

#[cfg(test)]
mod action_binding_tests {
    use super::*;
    use crate::testing::environment::FakeEnvironment;
    use futures::{executor::LocalPool, task::LocalSpawnExt};

    #[test]
    fn switching_off_a_registration_without_a_supervisor_unblocks_profile_data() {
        use crate::preview::settings::ProfileDataUnavailable;
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("fixture task"));
        let peer = FakeEnvironment::new("peer", spawn.clone());
        let platform = peer.platform();
        let runtime = || {
            ClientRuntime::new(
                platform.clone(),
                ClientStore::default(),
                OrchestrationV2CreationSource::Web,
                spawn.clone(),
            )
        };
        let original = runtime();
        let id = pool
            .run_until(original.pair(peer.pairing()))
            .expect("persist registration");
        let restarted = runtime();
        // Restore lists registrations even when start_saved fails before a supervisor exists.
        restarted.list(id.clone(), "Studio".into(), true);
        let settings = restarted.browser_settings();
        assert_eq!(
            settings.profile_data_availability(),
            Err(ProfileDataUnavailable::Offline("Studio".into()))
        );
        pool.run_until(restarted.set_saved_environment_enabled(&id, false))
            .expect("switch off");
        assert_eq!(restarted.environments()[0].state.phase, Phase::Blocked);
        assert_eq!(
            settings.profile_data_availability(),
            Err(ProfileDataUnavailable::NoBrowser)
        );
    }

    #[test]
    fn restore_failure_refreshes_an_existing_registration_enabled_flag() {
        let pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |task| spawner.spawn_local(task).expect("fixture task"));
        let peer = FakeEnvironment::new("peer", spawn.clone());
        let restored = ClientRuntime::new(
            peer.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let id = EnvironmentId("peer".into());
        restored.list(id.clone(), "Studio".into(), false);
        assert!(restored.enabled_environments().is_empty());
        // Like restore after start_saved fails, refresh the placeholder without attaching a client.
        restored.list(id.clone(), "Studio".into(), true);
        assert_eq!(restored.enabled_environments()[0].id, id);
        assert!(restored.environments()[0].state.desired);
    }

    #[test]
    fn action_binding_requires_a_live_session_and_target() {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| {
            spawner.spawn_local(future).expect("fixture task");
        });
        let peer = FakeEnvironment::new("peer", spawn.clone());
        let id = EnvironmentId("peer".into());
        let runtime = ClientRuntime::new(
            peer.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        runtime
            .store()
            .set_connection(id.clone(), ConnectionState::default());
        assert!(matches!(
            runtime.bind_action(&id, "task"),
            Err(ClientError::Disconnected)
        ));

        pool.run_until(runtime.pair(peer.pairing())).expect("pair");
        pool.run_until_stalled();
        let binding = runtime.bind_action(&id, "task").expect("live session");
        assert!(binding.check(&runtime, Some(&"task")).is_ok());
        assert!(matches!(
            binding.check(&runtime, Some(&"different task")),
            Err(ClientError::SessionChanged)
        ));
        assert!(matches!(
            binding.check(&runtime, None),
            Err(ClientError::SessionChanged)
        ));

        // During replacement the registry no longer has the previous live endpoint, while
        // its driver still owns the previous store generation.
        let client = runtime.inner.environments.borrow_mut()[0].client.take();
        assert!(
            runtime
                .store()
                .session_is_current(&id, binding.generation())
        );
        assert!(matches!(
            binding.endpoint(&runtime, Some(&"task")),
            Err(ClientError::SessionChanged)
        ));
        runtime.inner.environments.borrow_mut()[0].client = client;

        runtime.store().disconnect(&id, binding.generation());
        assert!(
            runtime
                .client(&id)
                .and_then(|client| client.session())
                .is_some()
        );
        assert!(matches!(
            runtime.bind_action(&id, "task"),
            Err(ClientError::Disconnected)
        ));
        assert!(matches!(
            binding.endpoint(&runtime, Some(&"task")),
            Err(ClientError::SessionChanged)
        ));
    }
}
