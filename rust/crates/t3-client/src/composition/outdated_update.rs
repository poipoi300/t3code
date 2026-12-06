//! O06: updating a saved server that is too old for this client, before any session can open
//! (`OutdatedServerUpdateAction`, `createOutdatedServerUpdateCommand`).
//!
//! The normal connection refuses such a host at its protocol check, so the client never reads
//! its config. The update opens a bare socket that calls only the self-update RPCs
//! (`ConnectionResolver::update_outdated_host`), then starts the environment again once the host
//! answers with a compatible descriptor. The host repeats its own scope and policy checks.

use super::server_updates::crosses_update_track;
use super::*;
use crate::connection::socket::PlatformSessionFactory;
use crate::connection::{ConnectionMode, ConnectionResolver, OutdatedHostUpdateResult};
use crate::services::updates::{
    OutdatedServerUpdateTarget, describe_outdated_server, until_removed,
};
use std::collections::btree_map::Entry;
use t3_contracts::environment::ORCHESTRATION_PROTOCOL_VERSION;
use t3_contracts::server::ServerSelfUpdateInput;

/// What the connect screen can offer for an outdated host, read from its descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutdatedServer {
    /// It can install `target` itself; `from` is the version it runs.
    Updatable { from: String },
    /// Moving it to the target crosses Stable and Nightly, which only a track switch may do.
    CrossesTrack { from: String },
    /// Already compatible (updated by hand); starting it again is enough.
    Compatible { version: String },
}

pub(super) type PendingOutdatedUpdates = Rc<RefCell<BTreeMap<EnvironmentId, Rc<()>>>>;

struct PendingOutdatedUpdate {
    pending: PendingOutdatedUpdates,
    environment: EnvironmentId,
    reservation: Rc<()>,
}

impl Drop for PendingOutdatedUpdate {
    fn drop(&mut self) {
        let mut pending = self.pending.borrow_mut();
        // Removal can release the slot before this task observes cancellation.
        if pending
            .get(&self.environment)
            .is_some_and(|reservation| Rc::ptr_eq(reservation, &self.reservation))
        {
            pending.remove(&self.environment);
        }
    }
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    /// Whether `environment`'s last connection was refused because its server is older than
    /// this client and can update itself (`entry.serverUpdateRequired`).
    pub fn server_update_required(&self, environment: &EnvironmentId) -> bool {
        self.environments()
            .into_iter()
            .find(|entry| &entry.id == environment)
            .and_then(|entry| entry.state.last_failure)
            .is_some_and(|failure| failure.server_update_required)
    }

    /// The saved routes and a session identity to reach `environment` with. An identity the
    /// authorization already holds is reused; otherwise one is captured as a connection would.
    async fn outdated_target(
        &self,
        environment: &EnvironmentId,
    ) -> Result<(crate::environment::SessionIdentity, Vec<Route>), ClientError> {
        let (routes, generation) = {
            let registry = self.load_registry().await?;
            let handle = registry
                .get(environment)
                .ok_or(ClientError::EnvironmentMismatch)?;
            (
                handle.registration().routes.clone(),
                handle.supervisor().state().generation,
            )
        };
        let authorization = &self.inner.authorization;
        if let Some(identity) = authorization.session(environment) {
            return Ok((identity, routes));
        }
        let relay = routes
            .iter()
            .filter(|route| route.mode == ConnectionMode::Relay)
            .count();
        let need = match relay {
            0 => crate::authorization::IdentityNeed::Never,
            count if count == routes.len() => crate::authorization::IdentityNeed::Required,
            _ => crate::authorization::IdentityNeed::Optional,
        };
        authorization.allow_environment(environment);
        let identity = authorization
            .capture_session(environment.clone(), generation, need)
            .await
            .map_err(|error| ClientError::InvalidPayload(error.to_string()))?;
        Ok((identity, routes))
    }

    fn outdated_resolver(&self) -> (ConnectionResolver, PlatformSessionFactory) {
        let shared: Rc<dyn Platform> = Rc::new(self.inner.platform.clone());
        let authorization = self.inner.authorization.clone();
        (
            ConnectionResolver::new(shared.clone(), authorization.clone()),
            PlatformSessionFactory::new(shared, authorization),
        )
    }

    /// Reads an outdated host's descriptor (`describeOutdatedHost`): the only way to learn the
    /// version a host behind the protocol gate runs.
    pub fn describe_outdated_server(
        &self,
        environment: &EnvironmentId,
        target_version: String,
    ) -> LocalBoxFuture<'static, Result<OutdatedServer, ClientError>> {
        let this = self.clone();
        let environment = environment.clone();
        async move {
            if !this.server_update_required(&environment) {
                return Err(ClientError::Unsupported("outdated server update"));
            }
            let (identity, routes) = this.outdated_target(&environment).await?;
            let (resolver, _) = this.outdated_resolver();
            let prepared =
                describe_outdated_server(&resolver, &this.inner.platform, &routes, &identity)
                    .await?;
            let descriptor = prepared.descriptor.ok_or_else(|| {
                ClientError::InvalidPayload("host descriptor is unavailable".into())
            })?;
            let from = descriptor.server_version.0;
            Ok(
                if descriptor.orchestration_protocol_version.unwrap_or(1)
                    == ORCHESTRATION_PROTOCOL_VERSION
                {
                    OutdatedServer::Compatible { version: from }
                } else if crosses_update_track(&from, &target_version) {
                    OutdatedServer::CrossesTrack { from }
                } else {
                    OutdatedServer::Updatable { from }
                },
            )
        }
        .boxed_local()
    }

    /// Updates an outdated host to `target_version` and starts it again
    /// (`updateOutdatedServer`). Answers the version it came back on. Progress and failure show
    /// in [`Self::server_updates`]'s state for `environment`, as for a connected update.
    /// Another request for that environment is cancelled while an update is pending.
    pub fn update_outdated_server(
        &self,
        environment: &EnvironmentId,
        target_version: String,
        from_version: Option<String>,
    ) -> LocalBoxFuture<'static, Result<String, ClientError>> {
        let pending = self.inner.pending_outdated_updates.clone();
        let reservation = Rc::new(());
        {
            let mut pending = pending.borrow_mut();
            let Entry::Vacant(entry) = pending.entry(environment.clone()) else {
                return async { Err(ClientError::Cancelled) }.boxed_local();
            };
            entry.insert(reservation.clone());
        }
        let update = PendingOutdatedUpdate {
            pending,
            environment: environment.clone(),
            reservation,
        };
        if !self.server_update_required(environment) {
            return async { Err(ClientError::Unsupported("outdated server update")) }.boxed_local();
        }
        let state = self.server_updates().state(environment.clone());
        let this = self.clone();
        let environment = environment.clone();
        self.owned(
            async move {
                // Keep the reservation with the operation across navigation between controls.
                let _update = update;
                let (identity, routes) =
                    until_removed(&state, this.outdated_target(&environment)).await?;
                let (resolver, factory) = this.outdated_resolver();
                let restart = this.clone();
                let restarted = environment.clone();
                let result = this
                    .server_updates()
                    .run_outdated(
                        &resolver,
                        &factory,
                        OutdatedServerUpdateTarget {
                            identity,
                            routes,
                            input: ServerSelfUpdateInput {
                                target_version: target_version.into(),
                                channel: None,
                                target_database_migration: None,
                            },
                            from_version,
                        },
                        move || restart.reconnect(&restarted),
                    )
                    .await?;
                Ok(match result {
                    OutdatedHostUpdateResult::AlreadyCompatible { target_version } => {
                        target_version
                    }
                    OutdatedHostUpdateResult::Updated(result) => result.target_version.0,
                })
            }
            .boxed_local(),
            || Err(ClientError::Cancelled),
        )
    }
}
