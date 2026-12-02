//! A device hub address and ticket from the installed connection's credentials.

use crate::{
    authorization::{AuthorizationError, Sensitive},
    device::DeviceHubAccess,
    permissions::EnvironmentHttpClient,
    services::http::resolve_device_hub_access,
};

/// The hub route the server mounts (`DEVICE_HUB_ROUTE_PREFIX`); `DeviceServiceState::hub_base_path`.
pub const DEVICE_HUB_BASE_PATH: &str = "/api/device-hub";

impl EnvironmentHttpClient {
    /// TypeScript's `useDeviceHubAccess`: the ticket query also names the host the hub serves.
    pub(crate) async fn open_device_hub_access(
        &self,
        host_id: &str,
    ) -> Result<Sensitive<DeviceHubAccess>, AuthorizationError> {
        if let Some(remote) = &self.remote {
            remote
                .validate_session_at(&self.prepared.session, self.authorization_revision)
                .await?;
        }
        let mut access = resolve_device_hub_access(self, &self.prepared, DEVICE_HUB_BASE_PATH)
            .await?
            .into_inner();
        if let Some(remote) = &self.remote {
            remote
                .validate_session_at(&self.prepared.session, self.authorization_revision)
                .await?;
        }
        access.query.insert("hostId".into(), host_id.to_owned());
        Ok(Sensitive(access))
    }
}
