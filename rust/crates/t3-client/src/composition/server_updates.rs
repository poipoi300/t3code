//! Managed server updates from the sidebar and About.
use super::*;
use crate::{
    services::{sessions::SessionBoundAction, updates::ServerUpdateService},
    view_logic::session::version::compare_release_versions,
};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    environment::{ServerSelfUpdateCapability, cli_release_channel},
    ipc::DesktopUpdateChannelSchema as Track,
    managed_policy::ManagedUpdatesMode,
    rpc::{RpcMethod as _, WsServerGetNpmReleaseRpc, WsServerUpdateServerRpc},
    server::{ServerConfig, ServerNpmReleaseInput, ServerSelfUpdateInput, ServerSelfUpdateResult},
};

pub struct PreparedServerUpdate {
    binding: SessionBoundAction<()>,
    environment: EnvironmentId,
    input: ServerSelfUpdateInput,
    /// A remote desktop app that installs its own feed's release.
    desktop_app: bool,
}

impl PreparedServerUpdate {
    pub fn target_version(&self) -> &str {
        &self.input.target_version.0
    }
}

fn refusal(message: impl Into<String>) -> ClientError {
    ClientError::Rejected {
        message: message.into(),
        detail: None,
    }
}

pub fn managed_update_denial(config: &ServerConfig, track: Option<&str>) -> Option<String> {
    let policy = config.managed_policy.as_ref()?;
    let updates = policy.limits.as_ref()?.updates.as_ref()?;
    if updates.mode == ManagedUpdatesMode::Off {
        return Some(format!(
            "{} manages T3 Code updates.",
            policy.organization.0
        ));
    }
    if updates.allow_nightly == Some(false) && track.is_some_and(|track| track != "stable") {
        return Some(format!(
            "{} manages T3 Code updates. Only stable releases can be installed.",
            policy.organization.0
        ));
    }
    None
}

pub fn crosses_update_track(from: &str, to: &str) -> bool {
    let (from, to) = (cli_release_channel(from), cli_release_channel(to));
    from != to && from != "preview" && to != "preview"
}

/// A remote desktop app that can update itself from its own feed (`supportsDesktopAppUpdate`).
pub fn updatable_desktop_app(config: &ServerConfig) -> bool {
    config.environment.capabilities.server_self_update
        == Some(ServerSelfUpdateCapability::DesktopManaged)
        && config.environment.capabilities.desktop_app_update == Some(true)
}

pub fn managed_server(config: &ServerConfig) -> bool {
    matches!(
        config.environment.capabilities.server_self_update,
        Some(ServerSelfUpdateCapability::BootService | ServerSelfUpdateCapability::Respawn)
    )
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn server_updates(&self) -> ServerUpdateService {
        self.inner.composer_updates.clone()
    }
    pub fn can_maintain_server(&self, id: &EnvironmentId) -> bool {
        self.client(id)
            .and_then(|client| client.session())
            .and_then(|endpoint| endpoint.grants_scope(AuthEnvironmentScope::EnvironmentMaintain))
            == Some(true)
    }
    fn managed_config(
        &self,
        id: &EnvironmentId,
        binding: &SessionBoundAction<()>,
    ) -> Result<(SessionEndpoint, Rc<ServerConfig>), ClientError> {
        self.maintained_config(id, binding, managed_server, "managed server update")
    }
    fn maintained_config(
        &self,
        id: &EnvironmentId,
        binding: &SessionBoundAction<()>,
        updatable: fn(&ServerConfig) -> bool,
        kind: &'static str,
    ) -> Result<(SessionEndpoint, Rc<ServerConfig>), ClientError> {
        let endpoint = binding.endpoint(self, Some(&()))?;
        if endpoint.grants_scope(AuthEnvironmentScope::EnvironmentMaintain) != Some(true) {
            return Err(ClientError::PermissionDenied {
                method: WsServerUpdateServerRpc::TAG.into(),
            });
        }
        let config = self
            .store()
            .snapshot()
            .environments
            .get(id)
            .and_then(|entry| entry.config.clone())
            .ok_or(ClientError::Disconnected)?;
        if !updatable(&config) {
            return Err(ClientError::Unsupported(kind));
        }
        Ok((endpoint, config))
    }
    pub fn prepare_server_update(
        &self,
        id: &EnvironmentId,
        version: String,
    ) -> Result<PreparedServerUpdate, ClientError> {
        let binding = self.bind_action(id, ())?;
        let (_, config) = self.managed_config(id, &binding)?;
        if let Some(reason) = managed_update_denial(&config, Some(cli_release_channel(&version))) {
            return Err(refusal(reason));
        }
        if crosses_update_track(&config.environment.server_version.0, &version) {
            return Err(refusal("Switch tracks in About → Update track"));
        }
        Ok(PreparedServerUpdate {
            binding,
            environment: id.clone(),
            input: ServerSelfUpdateInput {
                target_version: version.into(),
                channel: None,
                target_database_migration: None,
            },
            desktop_app: false,
        })
    }
    /// A remote desktop app's update ("Desktop app" in Update everything): the host installs
    /// its own feed's release and relaunches. `version` is the version this client asks for; the
    /// app may report another. Only a policy that refuses every update applies, as the app picks
    /// its own track.
    pub fn prepare_desktop_app_update(
        &self,
        id: &EnvironmentId,
        version: String,
    ) -> Result<PreparedServerUpdate, ClientError> {
        let binding = self.bind_action(id, ())?;
        let (_, config) =
            self.maintained_config(id, &binding, updatable_desktop_app, "desktop app update")?;
        if let Some(reason) = managed_update_denial(&config, None) {
            return Err(refusal(reason));
        }
        Ok(PreparedServerUpdate {
            binding,
            environment: id.clone(),
            input: ServerSelfUpdateInput {
                target_version: version.into(),
                channel: None,
                target_database_migration: None,
            },
            desktop_app: true,
        })
    }
    pub fn prepare_server_track_switch(
        &self,
        id: &EnvironmentId,
        track: Track,
    ) -> LocalBoxFuture<'static, Result<PreparedServerUpdate, ClientError>> {
        let binding = self.bind_action(id, ());
        let runtime = self.clone();
        let id = id.clone();
        async move {
            let binding = binding?;
            let (endpoint, config) = runtime.managed_config(&id, &binding)?;
            let (channel, spec, label) = match track {
                Track::Latest => ("stable", "latest", "Stable"),
                Track::Nightly => ("nightly", "nightly", "Nightly"),
            };
            if let Some(reason) = managed_update_denial(&config, Some(channel)) {
                return Err(refusal(reason));
            }
            if cli_release_channel(&config.environment.server_version.0) == "preview" {
                return Err(refusal("This server runs a preview build."));
            }
            if config.environment.capabilities.npm_release_lookup != Some(true) {
                return Err(refusal("This server does not support registry lookups. Update it before switching tracks."));
            }
            let release = endpoint
                .call::<WsServerGetNpmReleaseRpc>(ServerNpmReleaseInput { spec: spec.into() })
                .await?;
            let (_, config) = runtime.managed_config(&id, &binding)?;
            let release = release.filter(|release| cli_release_channel(&release.version) == channel)
                .ok_or_else(|| refusal(format!("Could not find the latest {label} release in this environment's npm registry.")))?;
            let current = &config.environment.server_version.0;
            if current == &release.version {
                return Err(refusal(format!("This server already runs the latest {label} release.")));
            }
            if crosses_update_track(current, &release.version) {
                let from = if cli_release_channel(current) == "nightly" {
                    "Nightly"
                } else {
                    "Stable"
                };
                match (config.environment.database_migration, release.database_migration) {
                    (None, _) => return Err(refusal(format!(
                        "This server predates database checks. Update it on {from} first."
                    ))),
                    (_, None) => return Err(refusal(format!(
                        "t3@{} predates database checks. Wait for a newer {label} release.",
                        release.version
                    ))),
                    (Some(database), Some(target)) if database > target => {
                        return Err(refusal(format!(
                            "This database has changes t3@{} does not support yet. Stay on {from} until {label} has them.",
                            release.version
                        )));
                    }
                    _ => {}
                }
            }
            if config.environment.capabilities.server_self_update
                == Some(ServerSelfUpdateCapability::BootService)
                && !compare_release_versions(&release.version, current).is_gt()
            {
                return Err(refusal(format!(
                    "Run `t3 update --channel {channel} --allow-downgrade` on this server."
                )));
            }
            Ok(PreparedServerUpdate {
                binding,
                environment: id,
                input: ServerSelfUpdateInput {
                    target_version: release.version.into(),
                    channel: Some(track),
                    target_database_migration: release.database_migration,
                },
                desktop_app: false,
            })
        }
        .boxed_local()
    }

    /// A confirmed update outlives either screen. The initial request remains bound
    /// to the reviewed session while the completion observer can follow its replacement.
    pub fn start_server_update(
        &self,
        update: PreparedServerUpdate,
    ) -> LocalBoxFuture<'static, Result<ServerSelfUpdateResult, ClientError>> {
        self.server_updates().dismiss_result(&update.environment);
        let runtime = self.clone();
        self.owned(
            async move { runtime.run_server_update(update).await }.boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }

    async fn run_server_update(
        &self,
        update: PreparedServerUpdate,
    ) -> Result<ServerSelfUpdateResult, ClientError> {
        let PreparedServerUpdate {
            binding,
            environment,
            input,
            desktop_app,
        } = update;
        let denial = if desktop_app {
            let (_, config) = self.maintained_config(
                &environment,
                &binding,
                updatable_desktop_app,
                "desktop app update",
            )?;
            managed_update_denial(&config, None)
        } else {
            let (_, config) = self.managed_config(&environment, &binding)?;
            managed_update_denial(&config, Some(cli_release_channel(&input.target_version.0)))
        };
        if let Some(reason) = denial {
            return Err(refusal(reason));
        }
        let host = super::composer_updates::ComposerUpdateHost {
            runtime: self.clone(),
            environment: environment.clone(),
            binding,
        };
        self.server_updates()
            .run(environment, &host, &self.inner.platform, input)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::crosses_update_track;

    #[test]
    fn only_stable_and_nightly_cross() {
        assert!(crosses_update_track("1.0.0", "1.1.0-nightly.20261201.1"));
        assert!(crosses_update_track("1.1.0-nightly.20261201.1", "1.1.0"));
        assert!(!crosses_update_track("1.0.0", "1.1.0"));
        assert!(!crosses_update_track(
            "1.0.0-preview.20261201.1",
            "1.1.0-nightly.20261201.1"
        ));
    }
}
