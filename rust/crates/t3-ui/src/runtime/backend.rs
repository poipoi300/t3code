//! The seam between the UI and the composed client core.
//!
//! The UI calls these methods and reads the `ClientStore`; it never applies server events,
//! retries commands or decides permissions. Production is `t3_client::composition::ClientRuntime`
//! (adapted below, started by `client.rs`); `demo::DemoBackend` drives the same store behind the
//! explicit demo switch (`host.rs`).

use std::rc::Rc;

use futures::future::LocalBoxFuture;
use futures::stream::LocalBoxStream;
use futures::{FutureExt, StreamExt};
use t3_client::ClientError;
use t3_client::composition::{ClientRuntime, CommandOutputLease, QueryLease};
use t3_client::connection::{ConnectedClient, ConnectionFailure, FailureKind, PairingInput};
use t3_client::platform::Platform;
use t3_client::services::resources::ResourcePolicy;
use t3_client::types::{EnvironmentId, ThreadKey};
use t3_contracts::base_schemas::TurnItemId;
use t3_contracts::orchestration_v2::{
    OrchestrationV2GetTurnItemInput, OrchestrationV2GetTurnItemResult, TurnItemFileChange,
};
use t3_contracts::rpc::WsOrchestrationV2GetTurnItemRpc;

pub use t3_client::composition::{EnvironmentEntry, SendError};

use super::services::{
    navigation::PaletteClient,
    thread_ops::{WorkspacePreparationRetry, workspace_preparation_retry},
};

/// The client the UI runs: the composition root over this target's host platform (the one type
/// that differs by target). Service bindings in `runtime/services/` build their handles from it.
#[cfg(not(target_arch = "wasm32"))]
pub type HostClient = ClientRuntime<t3_platform::NativePlatform>;
#[cfg(target_arch = "wasm32")]
pub type HostClient = ClientRuntime<t3_platform::WebPlatform>;

type FileChangeDetail = LocalBoxFuture<'static, Result<Option<TurnItemFileChange>, ClientError>>;

pub trait Backend {
    /// Pairs with the server the user described and registers it. Validation and its messages
    /// are the client's (`t3_client::connection::resolve_pairing_target`).
    fn pair(
        &self,
        input: PairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>>;

    /// The saved environments, in catalogue order.
    fn environments(&self) -> Vec<EnvironmentEntry>;

    /// Fires whenever [`Backend::environments`] would answer differently. Store data has its own
    /// subscription; this covers connection state, which the store does not hold.
    fn changes(&self) -> LocalBoxStream<'static, ()>;

    /// Starts following a thread (snapshot, then live events) while a screen shows it.
    fn open_thread(&self, key: &ThreadKey);

    /// Stops following a thread no screen shows. Its cached projection stays readable.
    fn close_thread(&self, key: &ThreadKey);

    /// Sends a user message as a new turn on `key`.
    fn send_message(
        &self,
        key: &ThreadKey,
        text: String,
    ) -> LocalBoxFuture<'static, Result<(), SendError>>;

    fn workspace_preparation_retry(&self) -> Option<WorkspacePreparationRetry> {
        None
    }

    fn command_output_streaming(&self, _environment: &EnvironmentId) -> bool {
        false
    }

    fn command_output(&self, _key: &ThreadKey, _item: &TurnItemId) -> Option<CommandOutputLease> {
        None
    }

    fn command_item_detail(
        &self,
        _environment: &EnvironmentId,
        _input: OrchestrationV2GetTurnItemInput,
    ) -> Option<QueryLease<OrchestrationV2GetTurnItemResult>> {
        None
    }

    fn file_change_detail(
        &self,
        _key: ThreadKey,
        _input: OrchestrationV2GetTurnItemInput,
    ) -> Option<FileChangeDetail> {
        None
    }

    fn connection_settings(
        &self,
    ) -> Option<Rc<dyn crate::screens::settings::connections::ConnectionSettings>> {
        None
    }

    fn palette(&self) -> Option<Rc<dyn PaletteClient>> {
        None
    }

    fn history_connection(&self, _environment: &EnvironmentId) -> Option<ConnectedClient> {
        None
    }

    /// The client itself, for the service bindings in `runtime/services/` (ui-package-addendum.md,
    /// "Client services"). None for the demo and an unavailable host.
    fn client(&self) -> Option<HostClient> {
        None
    }
}

/// The composition root is the backend: each method is the client's own.
impl<P: Platform + Clone + 'static> Backend for ClientRuntime<P> {
    fn workspace_preparation_retry(&self) -> Option<WorkspacePreparationRetry> {
        Some(workspace_preparation_retry(self))
    }

    fn command_output_streaming(&self, environment: &EnvironmentId) -> bool {
        ClientRuntime::command_output_streaming(self, environment)
    }

    fn command_output(&self, key: &ThreadKey, item: &TurnItemId) -> Option<CommandOutputLease> {
        Some(ClientRuntime::command_output(self, key, item))
    }

    fn command_item_detail(
        &self,
        environment: &EnvironmentId,
        input: OrchestrationV2GetTurnItemInput,
    ) -> Option<QueryLease<OrchestrationV2GetTurnItemResult>> {
        Some(self.query::<WsOrchestrationV2GetTurnItemRpc>(
            environment,
            input,
            ResourcePolicy::default(),
        ))
    }

    fn file_change_detail(
        &self,
        key: ThreadKey,
        input: OrchestrationV2GetTurnItemInput,
    ) -> Option<FileChangeDetail> {
        Some(self.diff_panel().file_change_detail(key, input))
    }

    fn pair(
        &self,
        input: PairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>> {
        ClientRuntime::pair(self, input)
    }

    fn environments(&self) -> Vec<EnvironmentEntry> {
        ClientRuntime::environments(self)
    }

    fn changes(&self) -> LocalBoxStream<'static, ()> {
        ClientRuntime::changes(self)
    }

    fn open_thread(&self, key: &ThreadKey) {
        ClientRuntime::open_thread(self, key);
    }

    fn close_thread(&self, key: &ThreadKey) {
        ClientRuntime::close_thread(self, key);
    }

    fn send_message(
        &self,
        key: &ThreadKey,
        text: String,
    ) -> LocalBoxFuture<'static, Result<(), SendError>> {
        ClientRuntime::send_message(self, key, text)
    }

    fn connection_settings(
        &self,
    ) -> Option<Rc<dyn crate::screens::settings::connections::ConnectionSettings>> {
        Some(Rc::new(self.clone()))
    }

    fn palette(&self) -> Option<Rc<dyn PaletteClient>> {
        use t3_client::navigation::palette_service::HostCommand;
        if let Some(origin) = configured_hosted_app_url(option_env!("T3_HOSTED_APP_URL")) {
            self.set_hosted_app_url(Some(origin));
        }
        let palette = ClientRuntime::palette(self);
        // The commands this UI can carry out (`screens/palette` handles `Action::Host`); without
        // this the service offers no host command at all.
        palette.set_host_commands(
            [
                HostCommand::FindThread,
                HostCommand::CopyPrompt,
                HostCommand::CopyPromptContext,
                HostCommand::CopyReference,
                HostCommand::LinkPullRequest,
                HostCommand::ShowPullRequests,
                HostCommand::ShareGuest,
                HostCommand::RestartSession,
                HostCommand::PinProject,
            ]
            .into(),
        );
        palette.set_hidden_root_actions(
            [
                "action:usage",
                "action:pull-requests",
                "action:new-project",
                "action:project-settings",
            ]
            .into(),
        );
        Some(Rc::new(palette))
    }

    fn history_connection(&self, environment: &EnvironmentId) -> Option<ConnectedClient> {
        ClientRuntime::client(self, environment)
    }

    fn client(&self) -> Option<HostClient> {
        // This runtime over the host's platform; a test runtime over another platform is not one.
        (self as &dyn std::any::Any)
            .downcast_ref::<HostClient>()
            .cloned()
    }
}

/// The client could not start on this host (no app data directory, storage that would not
/// open). Pairing answers with why, so the connect screen shows the reason, not a dead button.
pub struct Unavailable(pub String);

impl Backend for Unavailable {
    fn pair(
        &self,
        _input: PairingInput,
    ) -> LocalBoxFuture<'static, Result<EnvironmentId, ConnectionFailure>> {
        futures::future::ready(Err(ConnectionFailure {
            kind: FailureKind::Unsupported,
            detail: self.0.clone(),
            http_status: None,
            trace_id: None,
            hop: None,
            via: None,
            cause: None,
            server_update_required: false,
            verification_code: None,
        }))
        .boxed_local()
    }

    fn environments(&self) -> Vec<EnvironmentEntry> {
        Vec::new()
    }

    fn changes(&self) -> LocalBoxStream<'static, ()> {
        futures::stream::empty().boxed_local()
    }

    fn open_thread(&self, _key: &ThreadKey) {}

    fn close_thread(&self, _key: &ThreadKey) {}

    fn send_message(
        &self,
        _key: &ThreadKey,
        _text: String,
    ) -> LocalBoxFuture<'static, Result<(), SendError>> {
        futures::future::ready(Err(SendError::Disconnected)).boxed_local()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use t3_client::ClientStore;
    use t3_client::connection::resolve_pairing_target;
    use t3_client::testing::FakePlatform;
    use t3_client::types::ThreadId;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

    /// The client over a local pool: its operations run on runtime-owned tasks, which the
    /// spawner must run (a spawner that drops them answers "the client stopped").
    fn client() -> (futures::executor::LocalPool, Rc<dyn Backend>) {
        use futures::task::LocalSpawnExt;
        let pool = futures::executor::LocalPool::new();
        let spawner = pool.spawner();
        let backend: Rc<dyn Backend> = Rc::new(ClientRuntime::new(
            FakePlatform::default(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            Rc::new(move |future| {
                let _ = spawner.spawn_local(future);
            }),
        ));
        (pool, backend)
    }

    #[test]
    fn the_adapter_answers_with_the_composition_roots_own_results() {
        let (mut pool, backend) = client();
        let input = PairingInput {
            pairing_url: Some("https://example.test/pair".into()),
            ..PairingInput::default()
        };
        let Err(expected) = resolve_pairing_target(&input) else {
            panic!("a link without a token is invalid");
        };
        let failure = pool
            .run_until(backend.pair(input))
            .expect_err("the client's validation");
        assert_eq!(failure.detail, expected.detail);
        assert!(backend.environments().is_empty());
        let key = ThreadKey {
            environment: EnvironmentId("nowhere".into()),
            thread: ThreadId("thread".into()),
        };
        assert_eq!(
            pool.run_until(backend.send_message(&key, "  ".into())),
            Err(SendError::Rejected("Enter a message.".into()))
        );
        assert_eq!(
            pool.run_until(backend.send_message(&key, "hello".into())),
            Err(SendError::Disconnected)
        );
        backend.open_thread(&key);
        backend.close_thread(&key);
    }
}

/// `configuredHostedAppUrl()` without its default: this build's hosted app origin, when one was
/// set at build time (`VITE_HOSTED_APP_URL` on the web).
pub(crate) fn configured_hosted_app_url(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod hosted_app_url_tests {
    use super::configured_hosted_app_url;

    #[test]
    fn a_blank_or_missing_setting_leaves_the_default_in_force() {
        assert_eq!(configured_hosted_app_url(None), None);
        assert_eq!(configured_hosted_app_url(Some("  \n")), None);
        assert_eq!(
            configured_hosted_app_url(Some(" https://staging.example.test \n")).as_deref(),
            Some("https://staging.example.test")
        );
    }
}
