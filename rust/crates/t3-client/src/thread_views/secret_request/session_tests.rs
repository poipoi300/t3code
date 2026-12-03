//! `secrets.answerRequest` over a paired fake environment: what is sent, and when nothing is.
#![allow(clippy::unwrap_used)]

use super::*;
use crate::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::environment::{EnvironmentPlatform, FakeEnvironment},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use serde_json::json;
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const ANSWER: &str = "secrets.answerRequest";
const OPERATE: &[&str] = &["orchestration:read", "orchestration:operate"];

struct Fixture {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
    requests: SecretRequests<EnvironmentPlatform>,
    id: EnvironmentId,
}

impl Fixture {
    fn new(scopes: &[&str]) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).unwrap());
        let server = FakeEnvironment::new("env", spawn.clone());
        server.set_permissions(scopes);
        server.register(ANSWER, crate::testing::CallKind::Unary);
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
            requests: SecretRequests::new(runtime.clone()),
            runtime,
            id,
        }
    }

    fn bind(&self) -> BoundSecretAnswers {
        self.requests.bind(&self.id)
    }
}

fn item() -> TurnItemSecretRequest {
    serde_json::from_value(json!({
        "id":"item-1","threadId":"thread-1","type":"secret_request","runId":null,"nodeId":null,
        "providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,
        "ordinal":0,"status":"waiting","title":null,"startedAt":null,"completedAt":null,
        "updatedAt":"2026-11-14T00:00:00.000Z","label":"API key","reason":"Needed",
        "secretStatus":"pending"
    }))
    .unwrap()
}

fn save(secret: &str) -> SecretRequestAnswerInput {
    secret_request_answer_input(
        &item(),
        SecretRequestReply::Save {
            secret: secret.into(),
        },
    )
    .unwrap()
}

#[test]
fn a_reference_answer_sends_the_reference_and_never_a_value() {
    let mut fx = Fixture::new(OPERATE);
    fx.server.reply(ANSWER, Ok(Value::Null));
    let input = secret_request_answer_input(
        &item(),
        SecretRequestReply::Reference {
            source: SecretProviderId("vault".into()),
            reference: " op://Private/Acme/credential ".into(),
        },
    )
    .unwrap();
    let answered = fx.pool.run_until(fx.bind().answer(input));
    assert_eq!(answered, Ok(()));
    assert_eq!(
        fx.server.calls(ANSWER),
        [json!({
            "threadId":"thread-1","turnItemId":"item-1",
            "answer":{"type":"reference","reference":{"provider":"vault","reference":"op://Private/Acme/credential"}}
        })]
    );
}

#[test]
fn a_reference_that_is_not_the_providers_syntax_is_never_sent() {
    for reference in ["sk-live-1", "", "op://vault", "--help"] {
        assert!(
            secret_request_answer_input(
                &item(),
                SecretRequestReply::Reference {
                    source: SecretProviderId("vault".into()),
                    reference: reference.into(),
                },
            )
            .is_none(),
            "{reference:?}"
        );
    }
}

#[test]
fn a_replaced_session_refuses_the_answer_and_sends_nothing() {
    let mut fx = Fixture::new(OPERATE);
    let bound = fx.bind();
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();

    let answered = fx.pool.run_until(bound.answer(save("sk-1")));
    assert_eq!(answered, Err(SecretAnswerError::SessionChanged));
    assert_eq!(
        answered.unwrap_err().message().as_deref(),
        Some("Connection or selection changed. Review and try again.")
    );
    fx.pool.run_until_stalled();
    assert!(fx.server.calls(ANSWER).is_empty());

    // Answering again from the card binds the replacement session.
    fx.server.reply(ANSWER, Ok(Value::Null));
    assert_eq!(fx.pool.run_until(fx.bind().answer(save("sk-1"))), Ok(()));
    assert_eq!(fx.server.calls(ANSWER).len(), 1);
}

#[test]
fn an_answer_queued_on_a_closing_socket_was_not_sent() {
    let mut fx = Fixture::new(OPERATE);
    let bound = fx.bind();
    fx.server.disconnect_sockets();
    let answered = fx.pool.run_until(bound.answer(save("sk-1")));
    assert_eq!(answered, Err(SecretAnswerError::SessionChanged));
    assert!(fx.server.calls(ANSWER).is_empty());
}

#[test]
fn a_lost_reply_may_have_saved_and_is_never_sent_again() {
    let mut fx = Fixture::new(OPERATE);
    let bound = fx.bind();
    let _held = fx.server.defer_reply(ANSWER);
    let (done, outcome) = futures::channel::oneshot::channel();
    fx.pool
        .spawner()
        .spawn_local(async move {
            done.send(bound.answer(save("sk-1")).await).unwrap();
        })
        .unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(ANSWER).len(), 1);
    fx.server.disconnect_sockets();
    let error = fx.pool.run_until(outcome).unwrap().unwrap_err();
    assert_eq!(error, SecretAnswerError::DeliveryUnknown);
    assert_eq!(
        error.message().as_deref(),
        Some("Connection lost. The change may not have applied.")
    );
    fx.pool.run_until(fx.runtime.reconnect(&fx.id)).unwrap();
    fx.pool.run_until_stalled();
    assert_eq!(fx.server.calls(ANSWER).len(), 1, "never replayed");
}

/// As TS's `CLIENT_GUARDED_RPC_SCOPES`, the client leaves `secrets.answerRequest` to the
/// server, whose refusal the card shows as written.
#[test]
fn the_servers_authorization_refusal_is_shown_as_written() {
    let mut fx = Fixture::new(&["orchestration:read"]);
    fx.server.reply(
        ANSWER,
        Err(json!({"_tag":"EnvironmentAuthorizationError","message":"Fixture: orchestration:operate is required.","requiredScope":"orchestration:operate"})),
    );
    assert_eq!(
        fx.pool.run_until(fx.bind().answer(save("sk-1"))),
        Err(SecretAnswerError::Failed(
            "Fixture: orchestration:operate is required.".into()
        ))
    );
}

#[test]
fn an_unreadable_reference_names_its_provider_and_nothing_else() {
    let mut fx = Fixture::new(OPERATE);
    fx.server.reply(
        ANSWER,
        Err(json!({"_tag":"SecretRequestError","reason":"reference_unreadable","provider":"Personal vault"})),
    );
    let input = secret_request_answer_input(
        &item(),
        SecretRequestReply::Reference {
            source: SecretProviderId("vault".into()),
            reference: "op://Private/Acme/credential".into(),
        },
    )
    .unwrap();
    assert_eq!(
        fx.pool.run_until(fx.bind().answer(input)),
        Err(SecretAnswerError::Failed(
            "Could not read the secret from the secret provider \"Personal vault\". Unlock it and try again, or enter the value.".into()
        ))
    );
}
