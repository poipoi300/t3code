//! Live environment sessions and local platform state for settings pages.
use futures::{
    FutureExt,
    future::{LocalBoxFuture, join_all},
};
use t3_contracts::{
    rpc::{WsServerRemoveKeybindingRpc, WsServerUpsertKeybindingRpc},
    server::{ServerRemoveKeybindingInput, ServerUpsertKeybindingInput},
};

use super::service::SettingsScopeView;
use crate::rpc::{RpcCallError, RpcEndpoint};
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

/// Retains the typed RPC endpoint for the selected client's authenticated generation.
#[derive(Clone)]
pub struct SettingsSessions {
    resolve: Rc<ResolveSession>,
    storage: Rc<dyn Platform>,
    relay_configured: bool,
}

impl SettingsSessions {
    pub(crate) fn new<P: Platform + Clone + 'static>(
        client: &ClientRuntime<P>,
        storage: Rc<dyn Platform>,
    ) -> Self {
        let client = client.clone();
        Self {
            relay_configured: client.relay_environments().is_some(),
            storage,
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
