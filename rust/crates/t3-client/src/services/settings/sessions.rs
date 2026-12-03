//! Live environment sessions and local platform state for settings pages.
use futures::{
    FutureExt,
    future::{LocalBoxFuture, join_all},
};
use serde_json::{Value, json};
use t3_contracts::{
    rpc::{WsServerRemoveKeybindingRpc, WsServerUpdateSettingsRpc, WsServerUpsertKeybindingRpc},
    server::{ServerRemoveKeybindingInput, ServerUpsertKeybindingInput},
};

use super::{scoped::required_scopes_for_server_settings_patch, service::SettingsScopeView};
use crate::rpc::{RpcCallError, RpcEndpoint, RpcMethod};
use t3_contracts::auth::AuthEnvironmentScope;

use crate::{
    ClientError,
    composition::ClientRuntime,
    platform::{Platform, StorageArea, StorageKey, StorageWrite},
    rpc::SessionEndpoint,
    types::EnvironmentId,
};
use std::rc::Rc;

type ResolveSession = dyn Fn(&EnvironmentId) -> Option<(u64, u64, SessionEndpoint)>;
type BindSession = dyn Fn(&EnvironmentId) -> Result<BoundSettingsSession, ClientError>;
type BindDeviceSession =
    dyn Fn(&EnvironmentId) -> Result<super::devices::DeviceSession, ClientError>;

/// A settings action on the session the user was looking at. Once that session is replaced,
/// every request is refused with `SessionChanged` and nothing is sent.
#[derive(Clone)]
pub struct BoundSettingsSession(Rc<dyn Fn() -> Result<SessionEndpoint, ClientError>>);

impl BoundSettingsSession {
    pub fn session(&self) -> Result<SessionEndpoint, ClientError> {
        (self.0)()
    }

    /// Whether to offer a control that needs `scope`. A replaced session still offers it, so
    /// using it says why nothing was sent instead of doing nothing.
    pub fn offers(&self, scope: AuthEnvironmentScope) -> bool {
        match self.session() {
            Ok(session) => session.grants_scope(scope) == Some(true),
            Err(_) => true,
        }
    }

    /// One request on the bound session. A request that may have reached the server without
    /// an answer is `DeliveryUnknown`.
    pub async fn send<M: RpcMethod>(&self, input: M::Input) -> Result<M::Output, ClientError>
    where
        M::Output: 'static,
    {
        let session = self.session()?;
        session
            .command::<M>(input)
            .await
            .map_err(|error| match error {
                RpcCallError::Unknown => ClientError::DeliveryUnknown,
                RpcCallError::NotSent(ClientError::Disconnected) => ClientError::SessionChanged,
                error => error.into_client_error(),
            })
    }

    /// `server.updateSettings`, refused before sending unless the session grants every scope
    /// the patch needs: the contract leaves the method itself unguarded.
    pub async fn update_settings(&self, patch: Value) -> Result<(), ClientError> {
        let session = self.session()?;
        let granted = patch.as_object().is_some_and(|patch| {
            required_scopes_for_server_settings_patch(patch)
                .into_iter()
                .all(|scope| session.grants_scope(scope) == Some(true))
        });
        if !granted {
            return Err(ClientError::PermissionDenied {
                method: <WsServerUpdateSettingsRpc as RpcMethod>::NAME.into(),
            });
        }
        let payload = serde_json::from_value(json!({ "patch": patch }))?;
        self.send::<WsServerUpdateSettingsRpc>(payload)
            .await
            .map(drop)
    }
}

/// Retains the typed RPC endpoint for the selected client's authenticated generation.
#[derive(Clone)]
pub struct SettingsSessions {
    resolve: Rc<ResolveSession>,
    bind: Rc<BindSession>,
    device: Rc<BindDeviceSession>,
    storage: Rc<dyn Platform>,
    relay_configured: bool,
}

impl SettingsSessions {
    pub(crate) fn new<P: Platform + Clone + 'static>(
        client: &ClientRuntime<P>,
        storage: Rc<dyn Platform>,
    ) -> Self {
        let client = client.clone();
        let binding_client = client.clone();
        let device_client = client.clone();
        Self {
            relay_configured: client.relay_environments().is_some(),
            storage,
            bind: Rc::new(move |id| {
                let binding = binding_client.bind_action(id, ())?;
                let client = binding_client.clone();
                Ok(BoundSettingsSession(Rc::new(move || {
                    binding.endpoint(&client, Some(&()))
                })))
            }),
            device: Rc::new(move |id| {
                let binding = device_client.bind_action(id, ())?;
                let client = device_client.clone();
                Ok(super::devices::DeviceSession::new(
                    id.clone(),
                    client.scheduler().clone(),
                    Rc::new(move || binding.endpoint(&client, Some(&()))),
                ))
            }),
            resolve: Rc::new(move |id| {
                let peer = client.client(id)?;
                Some((peer.serial(), peer.state().generation.0, peer.session()?))
            }),
        }
    }
    pub fn new_device_host_id(&self) -> Result<String, ClientError> {
        Ok(crate::operations::allocate_command_id(self.storage.as_ref(), None)?.0)
    }
    /// Only builds configured with T3 Connect have an account gate for guest links.
    pub async fn guest_sign_in_required(&self) -> bool {
        self.relay_configured && matches!(self.storage.cloud_identity().await, Ok(None))
    }
    pub fn session(&self, id: &EnvironmentId) -> Option<(u64, u64, SessionEndpoint)> {
        (self.resolve)(id)
    }
    /// Ties an action to `id`'s current session.
    pub fn bind(&self, id: &EnvironmentId) -> Result<BoundSettingsSession, ClientError> {
        (self.bind)(id)
    }
    /// Ties device settings actions to `id`'s current session on the `"device"` command lane.
    pub fn device_session(
        &self,
        id: &EnvironmentId,
    ) -> Result<super::devices::DeviceSession, ClientError> {
        (self.device)(id)
    }
    pub async fn dismissed(&self) -> Result<Vec<String>, ClientError> {
        Ok(self
            .storage
            .list(
                StorageArea::Ordinary,
                "database-storage-notice-dismissed".into(),
            )
            .await?
            .into_iter()
            .map(|key| key.record)
            .collect())
    }
    pub async fn dismiss(&self, id: String) -> Result<(), ClientError> {
        let key = StorageKey::new("database-storage-notice-dismissed", None, id);
        self.storage
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key,
                    value: Some(b"true".to_vec()),
                }],
            )
            .await?;
        Ok(())
    }
}

#[derive(Clone)]
pub enum KeybindingEdit {
    Upsert(ServerUpsertKeybindingInput),
    Remove(ServerRemoveKeybindingInput),
}

impl SettingsSessions {
    pub fn edit_keybinding(
        &self,
        view: &SettingsScopeView,
        edit: KeybindingEdit,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let method = match &edit {
            KeybindingEdit::Upsert(_) => "server.upsertKeybinding",
            KeybindingEdit::Remove(_) => "server.removeKeybinding",
        };
        let sessions = view
            .selected
            .connected
            .iter()
            .map(|target| {
                self.session(&target.environment_id)
                    .map(|(_, _, session)| session)
                    .ok_or(ClientError::Disconnected)
            })
            .collect::<Result<Vec<_>, _>>();
        async move {
            let sessions = sessions?;
            if sessions.is_empty()
                || sessions.iter().any(|session| {
                    session.grants_scope(AuthEnvironmentScope::SettingsWrite) != Some(true)
                })
            {
                return Err(ClientError::PermissionDenied {
                    method: method.into(),
                });
            }
            let writes = join_all(sessions.into_iter().map(|session| {
                let edit = edit.clone();
                async move {
                    match edit {
                        KeybindingEdit::Upsert(input) => {
                            session.command::<WsServerUpsertKeybindingRpc>(input).await
                        }
                        KeybindingEdit::Remove(input) => {
                            session.command::<WsServerRemoveKeybindingRpc>(input).await
                        }
                    }
                    .map_err(RpcCallError::into_client_error)
                }
            }))
            .await;
            for write in writes {
                write?;
            }
            Ok(())
        }
        .boxed_local()
    }
}

#[cfg(test)]
mod tests;
