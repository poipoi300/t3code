//! Provider writes bound to the session their view opened on, and the scopes auth needs.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use std::rc::Rc;
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const UPDATE: &str = "server.updateSettings";
const COMPLETE: &str = "provider.auth.complete";
const MANAGE: &[&str] = &["orchestration:read", "providers:manage", "settings:write"];
const AUTH_METHODS: [&str; 6] = [
    "provider.auth.start",
    "provider.auth.respond",
    "provider.auth.complete",
    "provider.auth.cancel",
    "provider.auth.logout",
    "provider.auth.removeMethod",
];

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
        server.edit_config(|config| {
            config["settings"]["providerInstances"]["codex"] = json!({"driver":"codex"});
        });
        for method in AUTH_METHODS {
            server.register(method, crate::testing::CallKind::Unary);
        }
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

    fn bind(&self) -> BoundProviderSettings<EnvironmentPlatform> {
        ProviderSettings::new(&self.runtime).bind(&self.id).unwrap()
    }
}

fn waiting() -> Value {
    json!({
        "instanceId":"codex","phase":"verifying","flowId":"flow","authorizationUrl":null,
        "expiresAt":null,"message":null,"interaction":null
    })
}

fn codex() -> ProviderInstanceId {
    ProviderInstanceId("codex".into())
}

fn flow() -> TrimmedNonEmptyString {
    TrimmedNonEmptyString("flow".into())
}

fn hide_model() -> SettingsPatch {
    SettingsPatch::from_iter([(
        "setModelsHidden".into(),
        json!([{"provider":"codex","model":"fixture-model","hidden":true}]),
    )])
}

#[test]
fn a_write_bound_to_a_replaced_session_is_refused_and_sends_nothing() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();

    let updated = fx.pool.run_until(bound.update(hide_model()));
    assert!(
        matches!(updated, Err(ClientError::SessionChanged)),
        "{updated:?}"
    );
    let completed = fx.pool.run_until(bound.complete_auth(
        codex(),
        flow(),
        "http://127.0.0.1:1455/auth/callback?code=c&state=s",
    ));
    assert!(
        matches!(completed, Err(ClientError::SessionChanged)),
        "{completed:?}"
    );
    let removed = fx
        .pool
        .run_until(bound.mutate_instance(ProviderInstanceMutation::Remove {
            instance_id: codex(),
        }));
    assert!(
        matches!(removed, Err(ClientError::SessionChanged)),
        "{removed:?}"
    );
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(UPDATE).is_empty());
    assert!(fx.server.calls(COMPLETE).is_empty());
    // A new binding names the replacement session.
    assert!(fx.bind().session().is_ok());
}

#[test]
fn a_lost_reply_may_have_applied_and_is_not_sent_again() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    let _held = fx.server.defer_reply(COMPLETE);
    let (done, outcome) = futures::channel::oneshot::channel();
    let pasted = bound.clone();
    fx.pool
        .spawner()
        .spawn_local(async move {
            let result = pasted
                .complete_auth(
                    codex(),
                    flow(),
                    "http://127.0.0.1:1455/auth/callback?code=c&state=s",
                )
                .await;
            done.send(result).unwrap();
        })
        .unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(COMPLETE).len(), 1);
    fx.server.disconnect_sockets();
    let error = fx.pool.run_until(outcome).unwrap().unwrap_err();
    assert!(matches!(error, ClientError::DeliveryUnknown), "{error:?}");
    assert_eq!(
        error.to_string(),
        "Connection lost. The change may not have applied."
    );
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(COMPLETE).len(), 1, "never replayed");
}

/// A settings write (`bound_failure`, not the sign-in mapping) whose reply is lost.
#[test]
fn a_lost_settings_reply_may_have_applied_and_is_not_sent_again() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    let _held = fx.server.defer_reply(UPDATE);
    let (done, outcome) = futures::channel::oneshot::channel();
    fx.pool
        .spawner()
        .spawn_local(async move {
            done.send(bound.update(hide_model()).await).unwrap();
        })
        .unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(UPDATE).len(), 1);
    fx.server.disconnect_sockets();
    let error = fx.pool.run_until(outcome).unwrap().unwrap_err();
    assert!(matches!(error, ClientError::DeliveryUnknown), "{error:?}");
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(UPDATE).len(), 1, "never replayed");
}

#[test]
fn a_write_queued_on_a_closing_socket_reports_the_session_changed() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    fx.server.disconnect_sockets();
    let updated = fx.pool.run_until(bound.update(hide_model()));
    assert!(
        matches!(updated, Err(ClientError::SessionChanged)),
        "{updated:?}"
    );
    assert!(fx.server.calls(UPDATE).is_empty());
}

/// `provider.auth.*` and credential removal are `providers:manage`, as the server's
/// `rpc_scopes` and TS's `ProviderAuthenticationSection` (read-only without it) require.
#[test]
fn auth_actions_and_credential_removal_need_providers_manage() {
    let mut fx = Fixture::new(&["orchestration:read", "settings:write"]);
    let bound = fx.bind();
    let refused = |result: Result<ProviderAuthState, ClientError>| {
        assert!(
            matches!(&result, Err(ClientError::PermissionDenied { method }) if method == "providers:manage"),
            "{result:?}"
        );
    };
    refused(fx.pool.run_until(bound.start_auth(ProviderAuthStartInput {
        instance_id: codex(),
        method_id: None,
        return_url: None,
        callback_mode: None,
    })));
    refused(
        fx.pool
            .run_until(bound.respond_auth(ProviderAuthRespondInput {
                instance_id: codex(),
                flow_id: flow(),
                interaction_id: flow(),
                response: ProviderAuthResponse::Terminal {
                    data: "secret\r".into(),
                    size: None,
                },
            })),
    );
    refused(fx.pool.run_until(bound.complete_auth(
        codex(),
        flow(),
        "http://127.0.0.1:1455/auth/callback?code=c&state=s",
    )));
    refused(
        fx.pool
            .run_until(bound.cancel_auth(ProviderAuthCancelInput {
                instance_id: codex(),
                flow_id: flow(),
            })),
    );
    refused(fx.pool.run_until(bound.logout(ProviderSetupInput {
        instance_id: codex(),
    })));
    refused(
        fx.pool
            .run_until(bound.remove_auth_method(ProviderAuthRemoveMethodInput {
                instance_id: codex(),
                method_id: TrimmedNonEmptyString("chatgpt-profile:work".into()),
            })),
    );
    let deleted = fx
        .pool
        .run_until(bound.mutate_instance(ProviderInstanceMutation::Remove {
            instance_id: codex(),
        }));
    assert!(
        matches!(&deleted, Err(ClientError::PermissionDenied { method }) if method == "server.updateSettings"),
        "{deleted:?}"
    );
    fx.pool.run_until_stalled();
    for method in AUTH_METHODS.into_iter().chain([UPDATE]) {
        assert!(fx.server.calls(method).is_empty(), "{method} was sent");
    }
}

/// The pasted redirect URL is passed on trimmed, as the managed form sends it; the client
/// neither opens nor fetches it. An empty or over-long one is refused before sending.
#[test]
fn a_pasted_redirect_url_is_sent_trimmed_and_bounded() {
    let mut fx = Fixture::new(MANAGE);
    fx.server.reply(COMPLETE, Ok(waiting()));
    let bound = fx.bind();
    let url = "http://127.0.0.1:1455/auth/callback?code=private-code&state=private-state";
    let state = fx
        .pool
        .run_until(bound.complete_auth(codex(), flow(), &format!("  {url}\n")))
        .unwrap();
    assert_eq!(
        state.phase,
        t3_contracts::provider_setup::ProviderAuthPhase::Verifying
    );
    assert_eq!(
        fx.server.calls(COMPLETE),
        [json!({"instanceId":"codex","flowId":"flow","callbackUrl":url})]
    );
    for refused in [
        "   ".to_owned(),
        format!(
            "http://127.0.0.1:1455/{}",
            "a".repeat(MAX_CALLBACK_URL_LENGTH)
        ),
    ] {
        let result = fx
            .pool
            .run_until(bound.complete_auth(codex(), flow(), &refused));
        assert!(
            matches!(result, Err(ClientError::InvalidPayload(_))),
            "{result:?}"
        );
    }
    // The longest URL the contract takes still goes.
    fx.server.reply(COMPLETE, Ok(waiting()));
    let longest = format!(
        "http://127.0.0.1:1455/{}",
        "a".repeat(MAX_CALLBACK_URL_LENGTH - "http://127.0.0.1:1455/".len())
    );
    fx.pool
        .run_until(bound.complete_auth(codex(), flow(), &longest))
        .unwrap();
    assert_eq!(fx.server.calls(COMPLETE).len(), 2);
}

#[test]
fn terminal_input_longer_than_one_response_is_refused() {
    let mut fx = Fixture::new(MANAGE);
    let bound = fx.bind();
    let respond = |data: String| ProviderAuthRespondInput {
        instance_id: codex(),
        flow_id: flow(),
        interaction_id: flow(),
        response: ProviderAuthResponse::Terminal { data, size: None },
    };
    let result = fx
        .pool
        .run_until(bound.respond_auth(respond("é".repeat(MAX_TERMINAL_INPUT_LENGTH + 1))));
    assert!(
        matches!(result, Err(ClientError::InvalidPayload(_))),
        "{result:?}"
    );
    assert!(fx.server.calls("provider.auth.respond").is_empty());
    fx.server.reply("provider.auth.respond", Ok(waiting()));
    fx.pool
        .run_until(bound.respond_auth(respond("é".repeat(MAX_TERMINAL_INPUT_LENGTH))))
        .unwrap();
    assert_eq!(fx.server.calls("provider.auth.respond").len(), 1);
}

/// TS shows a `ProviderSetupError` as its `detail` (`ProviderSetupError.message`).
#[test]
fn a_refused_sign_in_reads_as_the_server_detail() {
    let mut fx = Fixture::new(MANAGE);
    fx.server.reply(
        COMPLETE,
        Err(json!({
            "_tag":"ProviderSetupError","instanceId":"codex","operation":"complete",
            "detail":"This redirect URL does not belong to the active ChatGPT sign-in."
        })),
    );
    let bound = fx.bind();
    let error = fx
        .pool
        .run_until(bound.complete_auth(codex(), flow(), "http://127.0.0.1:1/auth/callback"))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "This redirect URL does not belong to the active ChatGPT sign-in."
    );
}
