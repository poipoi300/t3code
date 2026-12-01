#![allow(clippy::unwrap_used)]

use super::*;
use crate::services::settings::service::source_control::{ForgeCredentialEdit, ForgeEditFailure};
use crate::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use t3_contracts::{
    orchestration_v2::OrchestrationV2CreationSource,
    rpc::{WsServerCheckSecretSourcePayload, WsServerCheckSecretSourceRpc},
    secret_reference::{SecretProviderId, SecretReference},
    source_control::SourceControlProviderKind,
};

const UPDATE: &str = "server.updateSettings";
const CHECK: &str = "server.checkSecretSource";

struct Fixture {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
    id: EnvironmentId,
}

impl Fixture {
    fn new(scopes: &[&str]) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        server.set_permissions(scopes);
        server.register(CHECK, crate::testing::CallKind::Unary);
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        let id = pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        Self {
            pool,
            server,
            runtime,
            id,
        }
    }

    fn bind(&self) -> BoundSettingsSession {
        self.runtime.settings_sessions().bind(&self.id).unwrap()
    }
}

fn check_input() -> WsServerCheckSecretSourcePayload {
    WsServerCheckSecretSourcePayload {
        source: SecretReference {
            provider: SecretProviderId("vault".into()),
            reference: "op://vault/item/field".into(),
        },
    }
}

fn add_provider() -> Value {
    json!({"secretProviders": {"vault": {
        "kind": "one_password", "label": "Vault", "config": {"account": "acct"}
    }}})
}

const MANAGE: &[&str] = &["orchestration:read", "providers:manage", "settings:write"];

#[test]
fn a_replaced_session_refuses_the_bound_action_and_sends_nothing() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();

    let saved = fx.pool.run_until(bound.update_settings(add_provider()));
    assert!(
        matches!(saved, Err(ClientError::SessionChanged)),
        "{saved:?}"
    );
    let checked = fx
        .pool
        .run_until(bound.send::<WsServerCheckSecretSourceRpc>(check_input()));
    assert!(
        matches!(checked, Err(ClientError::SessionChanged)),
        "{checked:?}"
    );
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPDATE).is_empty());
    assert!(fx.server.calls(CHECK).is_empty());

    // A new binding names the replacement session.
    assert!(fx.bind().session().is_ok());
}

#[test]
fn a_lost_reply_says_the_change_may_not_have_applied() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    let _held = fx.server.defer_reply(UPDATE);
    let (done, outcome) = futures::channel::oneshot::channel();
    let spawner = fx.pool.spawner();
    spawner
        .spawn_local(async move {
            done.send(bound.update_settings(add_provider()).await)
                .unwrap();
        })
        .unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(UPDATE).len(), 1);
    fx.server.disconnect_sockets();
    let error = fx.pool.run_until(outcome).unwrap().unwrap_err();
    assert_eq!(
        error.to_string(),
        "Connection lost. The change may not have applied."
    );
}

#[test]
fn a_bound_call_queued_on_a_closing_socket_reports_session_changed() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    fx.server.disconnect_sockets();
    let saved = fx.pool.run_until(bound.update_settings(add_provider()));
    assert!(
        matches!(saved, Err(ClientError::SessionChanged)),
        "expected SessionChanged, got {saved:?}"
    );
    assert!(fx.server.calls(UPDATE).is_empty());
}

#[test]
fn a_credential_edit_is_refused_once_its_session_is_replaced() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();
    let edit = fx.runtime.settings().edit_forge_credentials(
        fx.id.clone(),
        bound,
        SourceControlProviderKind("gitlab".into()),
        ForgeCredentialEdit::SignOut {
            host: "gitlab.com".into(),
        },
    );
    let outcome = fx.pool.run_until(edit);
    assert!(matches!(outcome, Err(ForgeEditFailure::SessionChanged)));
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPDATE).is_empty());
}

#[test]
fn a_settings_patch_needs_every_scope_it_touches() {
    // Removing a provider also clears the fields that read from it.
    let remove = json!({"secretProviders": {"vault": null}});
    for (scopes, patch) in [
        (
            &["orchestration:read", "settings:write"][..],
            add_provider(),
        ),
        (&["orchestration:read", "providers:manage"][..], remove),
        (
            &["orchestration:read", "providers:manage"][..],
            json!({"observability": {"otlpTracesUrl": "http://localhost:4318"}}),
        ),
    ] {
        let mut fx = Fixture::new(scopes);
        let bound = fx.bind();
        let refused = fx.pool.run_until(bound.update_settings(patch.clone()));
        assert!(
            matches!(refused, Err(ClientError::PermissionDenied { .. })),
            "{patch}: {refused:?}"
        );
        fx.pool.run_until_stalled();
        assert!(fx.server.calls(UPDATE).is_empty(), "{patch}");
    }
}

#[test]
fn the_command_palette_offers_secret_settings_only_where_providers_are_managed() {
    for managed in [false, true] {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        if managed {
            server.edit_config(|config| config["secretProviderSettings"] = json!(true));
        }
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing())).unwrap();
        pool.run_until_stalled();
        let offered = runtime
            .palette()
            .catalogue()
            .settings
            .iter()
            .any(|item| item.value == "setting:secret-providers");
        assert_eq!(offered, managed);
    }
}
