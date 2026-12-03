//! The managed ChatGPT account handoff (`ManagedCodexSetup` in `CodexSetupSection.tsx`).
//! A computer that cannot receive OpenAI's callback is signed in through this computer: the
//! primary server runs the sign-in, and its finished profile is imported into the target.
//! The profile carries tokens, so it never leaves [`ChatGptTransfer`].

use std::{future::Future, pin::pin};

use futures::{
    StreamExt,
    future::{Either, select},
    stream::select_all,
};
use t3_contracts::{
    auth::AuthEnvironmentScope as Scope,
    base_schemas::TrimmedNonEmptyString,
    provider_instance::ProviderInstanceId,
    provider_setup::{
        ChatGptHandoffInput, ChatGptHandoffState, ChatGptImportProfileInput,
        ChatGptReconnectProfileInput, ChatGptTransferredProfile, ProviderAuthMethod,
        ProviderAuthPhase, ProviderAuthState, ProviderInstallCancelInput, ProviderInstallState,
    },
    rpc::{
        WsChatGptHandoffSubscribeRpc, WsChatGptImportProfileRpc, WsChatGptReconnectProfileRpc,
        WsProviderInstallCancelRpc, WsServerRefreshProvidersRpc,
    },
};

use super::ProviderSettings;
use crate::{
    ClientError,
    composition::{ClientRuntime, first_run::CodexSetupMode},
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    types::EnvironmentId,
};

/// The primary server's sign-in stream failed or ended without a profile.
const INTERRUPTED: &str = "ChatGPT sign-in on the primary environment was interrupted. Try again.";
const UNFINISHED: &str = "ChatGPT sign-in could not finish. Try again.";

/// How a ChatGPT sign-in for an environment reaches OpenAI (`readSignInRouting`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChatGptSignInRoute {
    /// The environment receives its own loopback callback.
    Direct,
    /// Sign in on this computer's server, then import the profile into the environment.
    Handoff(EnvironmentId),
    Unavailable,
}

/// A finished sign-in waiting to be linked. It holds the account's tokens: it has no `Debug`
/// and no accessor, and only [`ChatGptHandoff::link`] sends it.
pub struct ChatGptTransfer(ChatGptTransferredProfile);

pub enum ChatGptHandoffStep {
    /// The target's managed runtime is being installed.
    Installing(ProviderInstallState),
    /// Progress of the sign-in on the primary server.
    Auth(Box<ProviderAuthState>),
}

/// The sessions a sign-in was started on.
pub(crate) struct SignInSessions<P: Platform + Clone + 'static> {
    client: ClientRuntime<P>,
    bound: Vec<(EnvironmentId, SessionBoundAction<ProviderInstanceId>)>,
    instance: ProviderInstanceId,
}

impl<P: Platform + Clone + 'static> SignInSessions<P> {
    /// Bound to `environment`'s live session as the sign-in is asked for.
    pub(crate) fn bound(
        client: &ClientRuntime<P>,
        environment: &EnvironmentId,
        instance: &ProviderInstanceId,
    ) -> Result<Self, ClientError> {
        Ok(Self {
            client: client.clone(),
            bound: vec![(
                environment.clone(),
                client.bind_action(environment, instance.clone())?,
            )],
            instance: instance.clone(),
        })
    }

    pub(crate) fn check(&self) -> Result<(), ClientError> {
        self.bound
            .iter()
            .try_for_each(|(_, binding)| binding.check(&self.client, Some(&self.instance)))
    }

    /// Waits for `work` while every session is current. A replacement ends the wait, and a
    /// result that arrives after one is refused.
    pub(crate) async fn during<T>(&self, work: impl Future<Output = T>) -> Result<T, ClientError> {
        self.check()?;
        let mut changes = select_all(
            self.bound
                .iter()
                .map(|(environment, _)| self.client.store().subscribe_environment(environment)),
        );
        let replaced = async {
            while self.check().is_ok() {
                if changes.next().await.is_none() {
                    futures::future::pending::<()>().await;
                }
            }
        };
        let value = match select(pin!(work), pin!(replaced)).await {
            Either::Left((value, _)) => value,
            Either::Right(_) => return Err(ClientError::SessionChanged),
        };
        self.check()?;
        Ok(value)
    }
}

/// A command whose reply was lost may have applied. A typed setup failure is its `detail`.
pub(crate) fn command_error(error: RpcCallError) -> ClientError {
    match error {
        RpcCallError::Unknown => ClientError::DeliveryUnknown,
        RpcCallError::NotSent(ClientError::Disconnected) => ClientError::SessionChanged,
        error => match error.into_client_error() {
            ClientError::Rejected {
                detail: Some(detail),
                ..
            } => ClientError::Rejected {
                message: detail,
                detail: None,
            },
            error => error,
        },
    }
}

fn refused(message: &str) -> ClientError {
    ClientError::Rejected {
        message: message.into(),
        detail: None,
    }
}

/// One sign-in of one Codex instance through the primary server, bound to the sessions of both
/// computers at the moment it was made.
pub struct ChatGptHandoff<P: Platform + Clone + 'static> {
    environment: EnvironmentId,
    primary: EnvironmentId,
    sessions: SignInSessions<P>,
}

impl<P: Platform + Clone + 'static> ChatGptHandoff<P> {
    fn endpoint(&self, environment: &EnvironmentId) -> Result<SessionEndpoint, ClientError> {
        self.sessions
            .bound
            .iter()
            .find(|(bound, _)| bound == environment)
            .ok_or(ClientError::SessionChanged)?
            .1
            .endpoint(&self.sessions.client, Some(&self.sessions.instance))
    }

    /// Fails once either computer's session is no longer the one this sign-in started on.
    pub fn check(&self) -> Result<(), ClientError> {
        self.sessions.check()
    }

    /// Fails once the target's session is not: [`Self::link`] needs no other.
    pub fn check_target(&self) -> Result<(), ClientError> {
        self.endpoint(&self.environment).map(drop)
    }

    /// Prepares the target, runs the sign-in on the primary server and returns the finished
    /// profile. Dropping the future ends the sign-in. `method` is the chosen auth method, and
    /// `enable` first turns on the managed Codex runtime.
    pub async fn authorize(
        &self,
        method: &str,
        enable: bool,
        mut progress: impl FnMut(ChatGptHandoffStep),
    ) -> Result<ChatGptTransfer, ClientError> {
        let sessions = &self.sessions;
        let first_run = sessions.client.first_run();
        let instance = &sessions.instance;
        sessions.check()?;
        if enable {
            first_run
                .enable_provider(&self.environment, instance, Some(CodexSetupMode::Managed))
                .await?;
        }
        let target = first_run
            .prepare_managed_codex(&self.environment, instance, sessions, &mut |state| {
                progress(ChatGptHandoffStep::Installing(state.clone()))
            })
            .await?;
        let profile = sessions
            .during(
                target.call::<WsChatGptReconnectProfileRpc>(ChatGptReconnectProfileInput {
                    instance_id: instance.clone(),
                    method_id: method.into(),
                }),
            )
            .await??;
        let mut states = self
            .endpoint(&self.primary)?
            .subscribe::<WsChatGptHandoffSubscribeRpc>(ChatGptHandoffInput {
                instance_id: instance.clone(),
                environment_id: t3_contracts::base_schemas::EnvironmentId(
                    self.environment.0.clone(),
                ),
                attempt_id: first_run.handoff_attempt_id()?,
                // The app is not a web page the callback could send the browser back to.
                return_url: String::new(),
                profile,
            });
        loop {
            match sessions.during(states.next()).await? {
                Some(Ok(ChatGptHandoffState::Auth { state })) => {
                    if matches!(
                        state.phase,
                        ProviderAuthPhase::Failed | ProviderAuthPhase::Cancelled
                    ) {
                        return Err(refused(state.message.as_deref().unwrap_or(UNFINISHED)));
                    }
                    progress(ChatGptHandoffStep::Auth(Box::new(state)));
                }
                Some(Ok(ChatGptHandoffState::Finished { profile })) => {
                    return Ok(ChatGptTransfer(profile));
                }
                Some(Err(_)) | None => return Err(refused(INTERRUPTED)),
            }
        }
    }

    /// Imports a finished sign-in into the target, on the session the sign-in started on.
    pub async fn link(&self, transfer: &ChatGptTransfer) -> Result<(), ClientError> {
        // The primary's part is over; only the target has to be the same session.
        let target = self.endpoint(&self.environment)?;
        target
            .command::<WsChatGptImportProfileRpc>(ChatGptImportProfileInput {
                instance_id: self.sessions.instance.clone(),
                profile: transfer.0.clone(),
            })
            .await
            .map_err(command_error)?;
        // The server does not refresh the provider snapshot after an import.
        let input =
            serde_json::from_value(serde_json::json!({"instanceId": self.sessions.instance}))?;
        let _ = target.call::<WsServerRefreshProvidersRpc>(input).await;
        Ok(())
    }

    /// Stops a runtime install this sign-in is waiting for.
    pub async fn cancel_install(
        &self,
        operation: TrimmedNonEmptyString,
    ) -> Result<(), ClientError> {
        self.endpoint(&self.environment)?
            .command::<WsProviderInstallCancelRpc>(ProviderInstallCancelInput {
                instance_id: self.sessions.instance.clone(),
                operation_id: operation,
            })
            .await
            .map_err(command_error)?;
        Ok(())
    }
}

impl<P: Platform + Clone + 'static> ProviderSettings<P> {
    pub fn chatgpt_sign_in_route(&self, environment: &EnvironmentId) -> ChatGptSignInRoute {
        let first_run = self.0.first_run();
        if first_run.local_sign_in(environment) {
            return ChatGptSignInRoute::Direct;
        }
        self.0
            .settings()
            .primary_environment()
            .filter(|primary| first_run.local_sign_in(primary) && first_run.can_manage(primary))
            .map_or(ChatGptSignInRoute::Unavailable, ChatGptSignInRoute::Handoff)
    }

    /// Binds a handoff to the live sessions of `environment` and of this computer.
    pub fn chatgpt_handoff(
        &self,
        environment: &EnvironmentId,
        instance: &ProviderInstanceId,
    ) -> Result<ChatGptHandoff<P>, ClientError> {
        let ChatGptSignInRoute::Handoff(primary) = self.chatgpt_sign_in_route(environment) else {
            return Err(ClientError::Unsupported("remote ChatGPT sign-in handoff"));
        };
        if !self.grants(environment, Scope::ProvidersManage) {
            return Err(ClientError::PermissionDenied {
                method: "providers:manage".into(),
            });
        }
        let bound = [environment, &primary]
            .into_iter()
            .map(|id| Ok((id.clone(), self.0.bind_action(id, instance.clone())?)))
            .collect::<Result<_, ClientError>>()?;
        Ok(ChatGptHandoff {
            environment: environment.clone(),
            primary,
            sessions: SignInSessions {
                client: self.0.clone(),
                bound,
                instance: instance.clone(),
            },
        })
    }
}

/// `usesChatGptSharing`: the provider is signed in with a ChatGPT plan it shares.
pub fn uses_chatgpt_sharing(provider: Option<&t3_contracts::server::ServerProvider>) -> bool {
    provider.is_some_and(|provider| {
        provider.auth.status == t3_contracts::server::ServerProviderAuthStatus::Authenticated
            && provider.auth.subscription_sharing == Some(Some(true))
    })
}

/// The saved ChatGPT accounts a sign-in can reuse.
pub fn chatgpt_saved_accounts(state: Option<&ProviderAuthState>) -> Vec<&ProviderAuthMethod> {
    state
        .and_then(|state| state.methods.as_deref())
        .unwrap_or_default()
        .iter()
        .filter(|method| method.id.0.starts_with("chatgpt-profile:"))
        .collect()
}

/// The account the server expects the user to continue with on OpenAI.
pub fn chatgpt_account_email<'a>(state: &'a ProviderAuthState, method: &str) -> Option<&'a str> {
    state
        .methods
        .as_deref()?
        .iter()
        .find(|candidate| candidate.id.0 == method)?
        .account_email
        .as_ref()?
        .as_ref()
        .map(|email| email.0.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::environment::FakeEnvironment;
    use futures::task::LocalSpawnExt;
    use serde_json::json;
    use std::rc::Rc;
    use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
    use t3_rpc::CallKind;

    #[test]
    fn a_chatgpt_command_that_never_left_reports_session_changed() {
        assert!(matches!(
            command_error(RpcCallError::NotSent(ClientError::Disconnected)),
            ClientError::SessionChanged
        ));
    }

    #[test]
    fn a_finished_sign_in_links_only_to_the_session_it_started_on() {
        let mut tasks = futures::executor::LocalPool::new();
        let local = tasks.spawner();
        let spawn: crate::composition::Spawner = Rc::new(move |future| {
            local.spawn_local(future).expect("schedule the fixture");
        });
        let server = |id: &str, origin: &str| {
            let server = FakeEnvironment::at_origin(id, origin, spawn.clone());
            server.set_permissions(&["orchestration:read", "providers:manage"]);
            server.edit_config(|config| {
                config["settings"]["providerInstances"]["codex"] =
                    json!({"driver":"codex","config":{"setupMode":"managed"}});
                config["providers"] = json!([{
                    "instanceId":"codex","driver":"codex","enabled":true,"installed":true,
                    "version":"1.0.0","status":"warning","auth":{"status":"unauthenticated"},
                    "checkedAt":"2026-11-21T00:00:00.000Z",
                    "setup":{"canAuthenticate":true,"canInstall":false},
                    "models":[],"slashCommands":[],"skills":[]
                }]);
            });
            for (method, kind) in [
                ("provider.install.subscribe", CallKind::Stream),
                ("provider.chatgpt.handoff.subscribe", CallKind::Stream),
                ("provider.chatgpt.reconnect-profile", CallKind::Unary),
                ("provider.chatgpt.import-profile", CallKind::Unary),
            ] {
                server.register(method, kind);
            }
            server
        };
        let primary = server("primary", "http://localhost:3499");
        let target = server("target", "https://server.test");
        target.stream_snapshot(
            "provider.install.subscribe",
            vec![json!({
                "driver":"codex","phase":"idle","operationId":null,"downloadedBytes":0,
                "totalBytes":null,"version":"2.0.0","installedVersion":"2.0.0",
                "canRemove":false,"message":null
            })],
        );
        target.reply("provider.chatgpt.reconnect-profile", Ok(json!(null)));
        primary.stream_snapshot(
            "provider.chatgpt.handoff.subscribe",
            vec![json!({"phase":"finished","profile":{
                "registration":{"clientId":"oaiapp_fixture"},
                "credentials":{
                    "clientId":"oaiapp_fixture","accessToken":"secret-access",
                    "refreshToken":"secret-refresh","idToken":"secret-identity",
                    "issuer":"https://auth.openai.test","expiresAt":4102444800000_u64,
                    "earliestRefreshAt":null,"scopes":["openid"],"subject":"subject","email":null
                }
            }})],
        );
        let store = crate::ClientStore::default();
        let client = ClientRuntime::new(
            primary.platform().with_environment(&target),
            store.clone(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        tasks.run_until(async {
            let this_computer = client.pair(primary.pairing()).await.expect("pair");
            let remote = client.pair(target.pairing()).await.expect("pair");
            client.supply_test_primary_route(&this_computer);
            let connected = || client.client(&remote).and_then(|c| c.session()).is_some();
            let mut changes = store.subscribe_environment(&remote);
            while !connected() || store.snapshot().environments[&remote].config.is_none() {
                changes.next().await.expect("connected");
            }
            let handoff = ProviderSettings::new(&client)
                .chatgpt_handoff(&remote, &ProviderInstanceId("codex".into()))
                .expect("bind");
            let transfer = handoff
                .authorize("chatgpt", false, |_| {})
                .await
                .expect("finished sign-in");
            handoff.check().expect("both sessions are live");

            // A finished sign-in no longer depends on this computer's session.
            let prior = store.snapshot().environments[&this_computer].session;
            let mut primary_changes = store.subscribe_environment(&this_computer);
            client.reconnect(&this_computer).await.expect("reconnect");
            while store.snapshot().environments[&this_computer].session == prior {
                primary_changes.next().await.expect("a new session");
            }
            assert!(matches!(handoff.check(), Err(ClientError::SessionChanged)));
            handoff.check_target().expect("the target is untouched");

            let prior = store.snapshot().environments[&remote].session;
            client.reconnect(&remote).await.expect("reconnect");
            while store.snapshot().environments[&remote].session == prior || !connected() {
                changes.next().await.expect("a new session");
            }
            assert!(matches!(
                handoff.check_target(),
                Err(ClientError::SessionChanged)
            ));
            assert!(matches!(
                handoff.link(&transfer).await,
                Err(ClientError::SessionChanged)
            ));
            assert!(target.calls("provider.chatgpt.import-profile").is_empty());
        });
    }
}
