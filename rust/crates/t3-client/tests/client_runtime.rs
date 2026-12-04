//! The composition root against an in-process server: pairing, thread demand, removal, restore.
#![allow(clippy::unwrap_used)]

mod support {
    pub mod fake_server;
}

use support::fake_server::*;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, RelayConfig, SendError, SshPairingInput},
    connection::{ConnectionMode, PairingInput, Phase, Time},
    environment::EnvironmentRegistry,
    platform::{NetworkStatus, Storage, StorageArea},
    rpc::SessionEndpoint,
    types::{SyncStatus, ThreadKey},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const ENV: &str = "env";

fn runtime(harness: &Harness) -> ClientRuntime<TestPlatform> {
    ClientRuntime::new(
        harness.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        harness.spawner(),
    )
}

fn pairing() -> PairingInput {
    PairingInput {
        pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
        ..PairingInput::default()
    }
}

fn key(id: &str) -> ThreadKey {
    ThreadKey {
        environment: environment(ENV),
        thread: thread(id),
    }
}

fn paired(harness: &mut Harness) -> ClientRuntime<TestPlatform> {
    let client = runtime(harness);
    let pairing = client.pair(pairing());
    let id = harness.run(pairing).unwrap();
    assert_eq!(id, environment(ENV));
    harness.settle();
    client
}

#[test]
fn pairing_connects_lists_and_loads_the_shell_into_the_shared_store() {
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    let error = harness
        .run(client.pair(PairingInput::default()))
        .unwrap_err();
    assert_eq!(error.detail, "Enter a backend URL.");
    assert!(client.environments().is_empty());

    let id = harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    let entries = client.environments();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, id);
    assert_eq!(entries[0].label, "Fake host");
    assert_eq!(entries[0].state.phase, Phase::Connected);
    let snapshot = client.store().snapshot();
    let shell = t3_client::state::selectors::shell(&snapshot, &id).unwrap();
    assert_eq!(shell.status, SyncStatus::Live);
    assert_eq!(client.store().shared_shell(&id).unwrap().threads.len(), 2);
}

#[test]
fn opens_are_counted_and_threads_opened_before_connecting_follow_once_connected() {
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    client.open_thread(&key("t1"));
    let id = harness.run(client.pair(pairing())).unwrap();
    assert_eq!(id, environment(ENV));
    harness.settle();
    assert_eq!(harness.server().thread_subscribes("t1"), 1);
    assert!(client.store().shared_thread(&key("t1")).is_some());

    client.open_thread(&key("t1"));
    client.close_thread(&key("t1"));
    harness.settle();
    assert_eq!(
        harness.server().open_threads_of("t1"),
        1,
        "one open remains"
    );
    client.close_thread(&key("t1"));
    harness.settle();
    assert_eq!(harness.server().open_threads_of("t1"), 0);
    // An unmatched close is harmless.
    client.close_thread(&key("t1"));
}

#[test]
fn removing_an_environment_ends_its_follows_and_forgets_its_data_and_credentials() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    client.open_thread(&key("t1"));
    harness.settle();
    assert_eq!(harness.server().open_thread_streams(), 1);
    let platform = harness.platform.clone();
    let credentials = harness.run(async move {
        platform
            .list(StorageArea::Secure, "connection-credential".into())
            .await
            .unwrap()
    });
    assert_eq!(credentials.len(), 1);

    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    assert!(client.environments().is_empty());
    assert_eq!(harness.server().open_thread_streams(), 0);
    assert_eq!(harness.server().state.borrow().sockets_open, 0);
    assert!(client.store().snapshot().environments.is_empty());
    let platform = harness.platform.clone();
    let credentials = harness.run(async move {
        platform
            .list(StorageArea::Secure, "connection-credential".into())
            .await
            .unwrap()
    });
    assert!(credentials.is_empty(), "the saved bearer is gone");
    // Opening a thread of the removed environment follows nothing.
    client.open_thread(&key("t1"));
    harness.settle();
    assert_eq!(harness.server().thread_subscribes("t1"), 1);
}

#[test]
fn a_new_runtime_restores_saved_environments_with_their_credentials() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    drop(client);
    harness.settle();
    assert_eq!(
        harness.server().state.borrow().sockets_open,
        0,
        "dropping closes"
    );

    let restored = runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.settle();
    let entries = restored.environments();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].state.phase, Phase::Connected);
    assert_eq!(harness.server().state.borrow().sockets_open, 1);
    restored.open_thread(&key("t2"));
    harness.settle();
    assert_eq!(harness.server().open_threads_of("t2"), 1);
}

#[test]
fn messages_need_text_and_a_live_session() {
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    assert_eq!(
        harness.run(client.send_message(&key("t1"), "hello".into())),
        Err(SendError::Disconnected)
    );
    let client = paired(&mut harness);
    assert_eq!(
        harness.run(client.send_message(&key("t1"), "   ".into())),
        Err(SendError::Rejected("Enter a message.".into()))
    );
}

#[test]
fn a_query_shares_one_driver_across_leases_and_stops_with_the_last() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let first = client.turn_diff(&key("t1"), 0, 2, false);
    let second = client.turn_diff(&key("t1"), 0, 2, false);
    harness.settle();
    assert!(std::rc::Rc::ptr_eq(first.resource(), second.resource()));
    assert_eq!(harness.server().state.borrow().turn_diffs, 1, "one driver");
    assert_eq!(
        harness
            .server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .find(|(tag, _)| tag == "orchestration.getTurnDiff")
            .and_then(|(_, payload)| payload.get("ignoreWhitespace")),
        Some(&serde_json::json!(false))
    );
    let value = first.resource().snapshot().value.unwrap();
    assert_eq!(value.diff, "diff --git a/x b/x");
    assert_eq!(value.to_turn_count, 2);
    let other = client.turn_diff(&key("t1"), 1, 2, false);
    harness.settle();
    assert_eq!(
        harness.server().state.borrow().turn_diffs,
        2,
        "another input, another query"
    );
    drop((first, other));
    assert!(!second.resource().is_closed(), "one lease still holds it");
    let resource = second.resource().clone();
    drop(second);
    assert!(resource.is_closed(), "the last lease stops the driver");
}

#[test]
fn a_mounted_unary_query_clears_its_error_on_disconnect() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let query = client.turn_diff(&key("t1"), 0, 2, false);
    harness.settle();
    let resource = query.resource();
    let last_good_value = resource
        .snapshot()
        .value
        .expect("the first query succeeded");
    assert_eq!(last_good_value.diff, "diff --git a/x b/x");

    harness.server().state.borrow_mut().rpc_script.insert(
        "orchestration.getTurnDiff".into(),
        [Err(serde_json::json!({"message":"Fixture query failed."}))].into(),
    );
    resource.invalidate();
    harness.settle();
    assert!(
        resource.snapshot().error.is_some(),
        "the server refused the query"
    );

    harness.server().hang_up();
    harness.settle();
    assert_ne!(client.environments()[0].state.phase, Phase::Connected);
    let disconnected = resource.snapshot();
    assert!(disconnected.error.is_none());
    assert_eq!(
        disconnected.value.as_deref(),
        Some(last_good_value.as_ref())
    );
}

#[test]
fn a_refused_message_stays_visible_with_the_servers_reason_until_dismissed() {
    use futures::{FutureExt, StreamExt};
    use t3_client::thread_views::composer::send::SendState;
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let mut changes = client.message_changes();
    assert_eq!(
        harness.run(client.send_message(&key("t1"), "hello".into())),
        Ok(())
    );
    harness.settle();
    assert!(
        changes.next().now_or_never().flatten().is_some(),
        "a change fired"
    );
    let pending = client.pending_messages(&key("t1"));
    assert_eq!(pending.len(), 1, "{pending:?}");
    let reason = "Failed to dispatch orchestration V2 command: service ProviderAdapterRegistry.get: No orchestration provider adapter is registered for codex.";
    assert!(
        matches!(&pending[0].state, SendState::Restored { reason: r, .. } if r == reason),
        "{:?}",
        pending[0].state
    );
    assert_eq!(client.draft_text(&key("t1")).as_deref(), Some("hello"));
    while changes.next().now_or_never().flatten().is_some() {}
    client.dismiss_message(&key("t1"), &pending[0].message.message_id);
    assert!(client.pending_messages(&key("t1")).is_empty());
    harness.settle();
    assert!(changes.next().now_or_never().flatten().is_some());
    assert_eq!(
        client.pending_messages(&key("t2")),
        vec![],
        "other threads see nothing"
    );
}

fn saved(harness: &mut Harness, area: StorageArea, namespace: &str) -> usize {
    let platform = harness.platform.clone();
    let namespace = namespace.to_owned();
    harness.run(async move { platform.list(area, namespace).await.unwrap().len() })
}

fn token_exchanges(harness: &Harness) -> usize {
    let state = harness.server().state.borrow();
    state
        .http
        .iter()
        .filter(|path| *path == "/oauth/token")
        .count()
}

fn registry(harness: &mut Harness) -> EnvironmentRegistry<SessionEndpoint> {
    let platform = harness.platform.clone();
    harness.run(async move {
        EnvironmentRegistry::load(
            &platform,
            NetworkStatus::Unknown,
            Time::from_platform(&platform),
        )
        .await
        .unwrap()
    })
}

#[test]
fn pairing_returns_once_saved_while_the_socket_keeps_failing() {
    // Review H2: TypeScript saves the registration and connects in the background.
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().refuse_sockets = true;
    let client = runtime(&harness);
    let id = harness.run(client.pair(pairing())).unwrap();
    assert_eq!(id, environment(ENV));
    harness.settle();
    let entries = client.environments();
    assert_eq!(entries.len(), 1, "listed while it keeps trying");
    assert_eq!(entries[0].label, "Fake host");
    assert!(
        matches!(entries[0].state.phase, Phase::Backoff | Phase::Connecting),
        "{:?}",
        entries[0].state
    );
    harness.server().state.borrow_mut().refuse_sockets = false;
    harness.advance(60_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn an_environment_unreachable_at_restore_keeps_retrying_and_shows_its_queued_messages() {
    // Review H2 and H3: restore waits for no server, and an offline start loses nothing.
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    harness.server().state.borrow_mut().hold_dispatches = true;
    assert_eq!(
        harness.run(client.send_message(&key("t1"), "queued".into())),
        Ok(())
    );
    harness.settle();
    drop(client);
    harness.settle();
    harness.server().state.borrow_mut().unreachable = true;
    let restored = runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.settle();
    let entries = restored.environments();
    assert_eq!(entries.len(), 1);
    assert_ne!(
        entries[0].state.phase,
        Phase::Blocked,
        "{:?}",
        entries[0].state
    );
    assert!(entries[0].state.desired);
    assert_eq!(
        restored.pending_messages(&key("t1")).len(),
        1,
        "its saved message is visible while it is offline"
    );
    harness.server().state.borrow_mut().unreachable = false;
    harness.advance(60_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn pairing_a_connected_environment_again_keeps_the_new_connection_live() {
    // Review M1: the replaced runtime must not publish over the new one.
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    // A screen still holds the first connection while the user pairs again.
    let first = client.client(&environment(ENV)).unwrap();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let watcher = {
        use futures::StreamExt;
        let (client, seen) = (client.clone(), seen.clone());
        let mut changes = client.changes();
        async move {
            while changes.next().await.is_some() {
                if let Some(entry) = client.environments().first() {
                    seen.borrow_mut().push(entry.state.desired);
                }
            }
        }
    };
    harness.spawn(watcher);
    harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    assert!(
        seen.borrow().iter().all(|desired| *desired),
        "the replaced runtime published over the new one: {:?}",
        seen.borrow()
    );
    let entries = client.environments();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].state.desired, "{:?}", entries[0].state);
    assert_eq!(entries[0].state.phase, Phase::Connected);
    assert_eq!(harness.server().state.borrow().sockets_open, 1);
    let connected = client.client(&environment(ENV)).unwrap();
    assert!(harness.run(async move { connected.ready().await }).is_ok());
    drop(first);
}

#[test]
fn removing_while_pairing_leaves_nothing_behind() {
    // Review M2: registry changes apply in the order they were asked for.
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    harness.server().state.borrow_mut().refuse_sockets = true;
    let pairing = client.pair(pairing());
    harness.spawn(async move {
        let _ = pairing.await;
    });
    harness.settle();
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.server().state.borrow_mut().refuse_sockets = false;
    harness.advance(60_000);
    assert!(client.environments().is_empty());
    assert_eq!(harness.server().state.borrow().sockets_open, 0);
    assert_eq!(
        saved(&mut harness, StorageArea::Secure, "connection-credential"),
        0
    );
}

#[test]
fn a_supervisor_that_stops_on_an_error_says_so_and_can_be_reconnected() {
    // Review M3.
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    harness.server().state.borrow_mut().fail_random = true;
    harness.server().hang_up();
    harness.settle();
    let entries = client.environments();
    assert_eq!(
        entries[0].state.phase,
        Phase::Blocked,
        "{:?}",
        entries[0].state
    );
    assert!(entries[0].state.last_failure.is_some());
    harness.server().state.borrow_mut().fail_random = false;
    harness.run(client.reconnect(&environment(ENV))).unwrap();
    harness.advance(10_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn restore_leaves_a_disabled_environment_disconnected() {
    // Review M4: TypeScript respects disabled environments.
    let mut harness = Harness::new(ENV);
    drop(paired(&mut harness));
    harness.settle();
    let mut saved_registry = registry(&mut harness);
    let platform = harness.platform.clone();
    harness.run(async move {
        saved_registry
            .set_enabled_persisted(
                &platform,
                &environment(ENV),
                false,
                Time::from_platform(&platform),
            )
            .await
            .unwrap();
    });
    let opened = harness.server().state.borrow().sockets_opened;
    let restored = runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(10_000);
    let entries = restored.environments();
    assert_eq!(entries.len(), 1, "still listed");
    assert!(!entries[0].state.desired, "{:?}", entries[0].state);
    assert_ne!(entries[0].state.phase, Phase::Connected);
    assert_eq!(harness.server().state.borrow().sockets_opened, opened);
    let enabled = registry(&mut harness)
        .get(&environment(ENV))
        .unwrap()
        .registration()
        .enabled;
    assert!(!enabled, "restore did not re-enable it");
}

#[test]
fn pairing_checks_the_address_before_spending_the_code_and_saves_an_outdated_server() {
    // Review M5: prepare_pairing_registration, as TypeScript's onboarding.
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    let elsewhere = PairingInput {
        expected_environment: Some(environment("other")),
        ..pairing()
    };
    let error = harness.run(client.pair(elsewhere)).unwrap_err();
    assert!(
        error.detail.contains("a different machine"),
        "{}",
        error.detail
    );
    assert_eq!(token_exchanges(&harness), 0, "the code is still unspent");
    assert!(client.environments().is_empty());

    harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    let impostor = PairingInput {
        pairing_url: Some("https://elsewhere.test/pair#token=second".into()),
        ..PairingInput::default()
    };
    let error = harness.run(client.pair(impostor)).unwrap_err();
    assert!(error.detail.contains("already saved"), "{}", error.detail);
    assert_eq!(token_exchanges(&harness), 1);

    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().outdated = true;
    let client = runtime(&harness);
    assert_eq!(
        harness.run(client.pair(pairing())),
        Ok(environment(ENV)),
        "saved so it can be updated from here"
    );
    harness.settle();
    let entries = client.environments();
    assert_eq!(entries.len(), 1);
    let failure = entries[0].state.last_failure.clone().unwrap();
    assert!(failure.server_update_required, "{failure:?}");

    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().anonymous = true;
    let client = runtime(&harness);
    assert_eq!(
        harness.run(client.pair(pairing())),
        Ok(environment(ENV)),
        "a host without a presentation still pairs"
    );
}

#[test]
fn removing_an_environment_forgets_its_queued_messages() {
    // Review M6: a later pairing of the same server must not deliver them unasked.
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    harness.server().state.borrow_mut().hold_dispatches = true;
    assert_eq!(
        harness.run(client.send_message(&key("t1"), "queued".into())),
        Ok(())
    );
    harness.settle();
    assert_eq!(saved(&mut harness, StorageArea::Ordinary, "outbox"), 1);
    assert_eq!(
        saved(&mut harness, StorageArea::Ordinary, "operation-outbox"),
        1
    );
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    assert_eq!(saved(&mut harness, StorageArea::Ordinary, "outbox"), 0);
    assert_eq!(
        saved(&mut harness, StorageArea::Ordinary, "operation-outbox"),
        0
    );
    harness.server().state.borrow_mut().hold_dispatches = false;
    harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    assert!(client.pending_messages(&key("t1")).is_empty());
}

fn relay_runtime(harness: &Harness) -> ClientRuntime<TestPlatform> {
    ClientRuntime::with_relay(
        harness.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        harness.spawner(),
        RelayConfig {
            relay_url: RELAY.into(),
            client_id: t3_contracts::relay::RelayPublicClientId::T3Web,
        },
    )
}

fn add_relay_route(harness: &mut Harness, client: &ClientRuntime<TestPlatform>, id: &str) {
    harness.run(client.refresh_relay());
    let review = client.relay_route_review(&environment(id)).unwrap();
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
}

fn sign_out_relay_host(harness: &mut Harness) {
    harness.server().state.borrow_mut().signed_in = false;
    harness
        .platform
        .fake
        .emit(t3_client::platform::PlatformEvent::CredentialsChanged);
    harness.settle();
}

fn route_modes(client: &ClientRuntime<TestPlatform>) -> Vec<ConnectionMode> {
    client.environments()[0]
        .routes
        .iter()
        .map(|route| route.mode.clone())
        .collect()
}

#[test]
fn a_linked_environment_is_discovered_through_the_relay_and_connects_with_a_minted_credential() {
    // C1: relay discovery, relay registration and the DPoP connect path, against a fake relay.
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    harness.settle();
    let discovered = client.relay_environments().unwrap();
    assert!(discovered.listed, "{discovered:?}");
    let linked = &discovered.environments[&environment(ENV)];
    assert_eq!(linked.environment.label.0, "Fake host");
    assert_eq!(
        linked.availability,
        t3_client::relay::RelayEnvironmentAvailability::Online,
        "{:?} {:?}",
        linked.error,
        harness.server().state.borrow().relay
    );

    let review = client.relay_route_review(&environment(ENV)).unwrap();
    assert_eq!(review.environment_id(), &environment(ENV));
    assert_eq!(review.relay_origin(), "https://relay.test");
    assert_eq!(review.http_origin(), ORIGIN);
    assert_eq!(review.socket_origin(), "wss://server.test");
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
    harness.advance(5_000);
    assert_eq!(route_modes(&client), [ConnectionMode::Relay]);
    assert_eq!(
        client.environments()[0].state.phase,
        Phase::Connected,
        "{:?}",
        client.environments()[0].state
    );
    let relay = harness.server().state.borrow().relay.clone();
    assert!(
        relay.contains(&"POST /v1/client/dpop-token".into()),
        "{relay:?}"
    );
    assert!(
        relay.contains(&"POST /v1/environments/env/connect".into()),
        "{relay:?}"
    );
    assert_eq!(
        saved(&mut harness, StorageArea::Secure, "connection-credential"),
        0,
        "a relay route stores no credential; each connection is minted"
    );
    assert!(
        client.diagnosis(&environment(ENV), None).is_none(),
        "connected"
    );

    // The route is saved: a new run connects through the relay again.
    drop(client);
    harness.settle();
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_eq!(route_modes(&restored), [ConnectionMode::Relay]);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn a_pending_relay_review_expires_if_the_saved_environment_reconnects() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    let id = environment(ENV);
    harness.run(client.pair(pairing())).unwrap();
    harness.run(client.refresh_relay());
    let review = client.relay_route_review(&id).unwrap();
    let original = client.store().snapshot().environments[&id].session;
    harness.run(client.reconnect(&id)).unwrap();
    harness.settle();
    assert_ne!(
        client.store().snapshot().environments[&id].session,
        original
    );
    assert!(matches!(
        harness.run(client.add_reviewed_relay_environment(review)),
        Err(t3_client::ClientError::SessionChanged)
    ));
    assert!(
        route_modes(&client)
            .iter()
            .all(|route| *route != ConnectionMode::Relay)
    );
}

#[test]
fn a_pending_relay_review_expires_if_the_account_signs_out() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();

    harness.server().state.borrow_mut().signed_in = false;
    assert!(matches!(
        harness.run(client.add_reviewed_relay_environment(review)),
        Err(t3_client::ClientError::SessionChanged)
    ));
    assert!(client.environments().is_empty());
    assert!(
        !harness
            .server()
            .state
            .borrow()
            .relay
            .iter()
            .any(|path| path.ends_with("/connect"))
    );
}

#[test]
fn a_relay_that_will_not_connect_is_diagnosed_on_the_relay_path() {
    let mut harness = Harness::new(ENV);
    {
        let mut state = harness.server().state.borrow_mut();
        state.signed_in = true;
        state.relay_refuses = true;
    }
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    let entry = &client.environments()[0];
    assert_ne!(entry.state.phase, Phase::Connected, "{:?}", entry.state);
    let diagnosis = client.diagnosis(&environment(ENV), Some("1.0.0")).unwrap();
    let failure = client.environments()[0].state.last_failure.clone().unwrap();
    assert_eq!(
        failure.kind,
        t3_client::connection::FailureKind::EndpointUnavailable,
        "{failure:?}"
    );
    assert_eq!(failure.trace_id.as_deref(), Some("relay-trace"));
    assert!(
        diagnosis
            .hops
            .iter()
            .any(|hop| hop.hop == t3_client::connection::ConnectionHop::Relay),
        "{diagnosis:?}"
    );
    assert!(
        diagnosis.headline.contains("Fake host"),
        "{}",
        diagnosis.headline
    );

    harness.server().state.borrow_mut().relay_refuses = false;
    harness.advance(120_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn signing_out_of_t3_connect_drops_relay_routes_and_keeps_direct_ones() {
    // TypeScript's removeRelayEnvironments: a relay-only environment goes; one with a direct
    // route keeps it and reconnects over it.
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    assert_eq!(
        route_modes(&client),
        [ConnectionMode::Remote, ConnectionMode::Relay]
    );
    harness.run(client.refresh_relay());
    assert!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.relay-dpop"
        ) > 0
    );
    let platform = harness.platform.clone();
    let old_cache =
        t3_client::persistence::relay_dpop_cache_key("https://old-relay.test", "t3-mobile")
            .unwrap();
    harness
        .run(async move {
            platform
                .write(
                    StorageArea::Secure,
                    vec![t3_client::platform::StorageWrite {
                        key: old_cache,
                        value: Some(b"unreadable old credential cache".to_vec()),
                    }],
                )
                .await
        })
        .unwrap();
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Ordinary,
            "authorization.relay-dpop"
        ),
        0
    );
    sign_out_relay_host(&mut harness);
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.relay-dpop"
        ),
        0
    );
    assert_eq!(
        saved(&mut harness, StorageArea::Secure, "connection-credential"),
        1
    );
    harness.advance(5_000);
    assert_eq!(route_modes(&client), [ConnectionMode::Remote]);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);

    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    harness.server().state.borrow_mut().direct_endpoints = Some(serde_json::json!([
        {"kind": "tailnet", "httpBaseUrl": "https://box.example.ts.net/"}
    ]));
    let client = relay_runtime(&harness);
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    assert!(
        client.environments()[0]
            .routes
            .iter()
            .any(|route| route.id.starts_with("learned:"))
    );
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.remote-dpop"
        ),
        1
    );
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Ordinary,
            "authorization.remote-dpop"
        ),
        0
    );
    sign_out_relay_host(&mut harness);
    harness.settle();
    assert!(client.environments().is_empty());
    assert_eq!(harness.server().state.borrow().sockets_open, 0);
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.remote-dpop"
        ),
        0
    );
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.relay-dpop"
        ),
        0
    );
    assert_eq!(
        saved(&mut harness, StorageArea::Secure, "connection-profile"),
        0
    );
}

#[test]
fn t3_connect_needs_a_relay() {
    let harness = Harness::new(ENV);
    let client = runtime(&harness);
    assert!(client.relay_route_review(&environment(ENV)).is_none());
    assert!(client.relay_environments().is_none());
}

#[test]
fn an_ssh_host_is_launched_by_the_desktop_reconnected_through_its_tunnel_and_torn_down_on_removal()
{
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    let id = harness
        .run(client.pair_ssh(SshPairingInput {
            target: serde_json::from_value(ssh_target("box")).unwrap(),
            label: None,
            expected_environment: None,
        }))
        .unwrap();
    assert_eq!(id, environment(ENV));
    harness.advance(5_000);
    assert_eq!(route_modes(&client), [ConnectionMode::Ssh]);
    assert_eq!(
        client.environments()[0].label,
        "box",
        "the alias when the host names nothing"
    );
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    assert_eq!(
        harness.server().state.borrow().ssh,
        ["provision box", "prepare box"]
    );

    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    assert_eq!(
        harness
            .server()
            .state
            .borrow()
            .ssh
            .last()
            .map(String::as_str),
        Some("disconnect box"),
        "the managed backend and tunnel outlive the session, so removal stops them"
    );
    assert_eq!(
        saved(&mut harness, StorageArea::Secure, "connection-credential"),
        0
    );

    let elsewhere = harness.run(client.pair_ssh(SshPairingInput {
        target: serde_json::from_value(ssh_target("box")).unwrap(),
        label: None,
        expected_environment: Some(environment("other")),
    }));
    assert!(
        elsewhere.is_err(),
        "an SSH host that is a different machine is refused"
    );
}

#[test]
fn an_open_command_row_streams_its_output_and_a_settled_one_is_kept_for_five_minutes() {
    // C6: TypeScript's commandOutput subscription rules (idle TTL 0, completed TTL 5 min).
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    assert!(client.command_output_streaming(&environment(ENV)));
    let item = t3_contracts::base_schemas::TurnItemId("cmd-1".into());
    harness.server().state.borrow_mut().command_running = true;
    let running = client.command_output(&key("t1"), &item);
    let second = client.command_output(&key("t1"), &item);
    harness.settle();
    assert_eq!(running.text().expect("the first frame"), "install\n12%");
    assert!(running.read(None).unwrap().running);
    assert_eq!(
        harness.server().state.borrow().command_output_subscribes,
        1,
        "readers of one row share one subscription"
    );
    drop((running, second));
    harness.settle();
    assert_eq!(
        harness.server().state.borrow().command_outputs_open,
        0,
        "a closed row receives nothing"
    );

    harness.server().state.borrow_mut().command_running = false;
    let settled = client.command_output(&key("t1"), &item);
    harness.settle();
    assert_eq!(settled.text().unwrap(), "install\n100%\n");
    assert!(!settled.read(None).unwrap().running);
    assert_eq!(
        harness.server().state.borrow().command_outputs_open,
        0,
        "the subscription ends once the command settles"
    );
    drop(settled);
    let reopened = client.command_output(&key("t1"), &item);
    assert_eq!(reopened.text().unwrap(), "install\n100%\n");
    drop(reopened);
    assert_eq!(harness.server().state.borrow().command_output_subscribes, 2);

    harness.advance(5 * 60_000 + 1_000);
    let expired = client.command_output(&key("t1"), &item);
    assert!(
        expired.read(None).is_none(),
        "loading again after five minutes"
    );
    harness.settle();
    assert!(expired.read(None).is_some());
    assert_eq!(harness.server().state.borrow().command_output_subscribes, 3);
}

#[test]
fn a_command_output_lease_resumes_with_a_fresh_tail_on_the_next_socket() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let item = t3_contracts::base_schemas::TurnItemId("cmd-1".into());
    harness.server().state.borrow_mut().command_running = true;
    let lease = client.command_output(&key("t1"), &item);
    harness.settle();
    assert_eq!(lease.text().as_deref(), Some("install\n12%"));
    let before = lease.read(None).unwrap().revision;

    {
        let mut server = harness.server().state.borrow_mut();
        server.command_running = false;
        server.command_snapshot = Some("install\nstep while offline\n50%".into());
    }
    harness.run(client.reconnect(&environment(ENV))).unwrap();
    harness.advance(5_000);
    let delta = lease.read(Some(before)).unwrap();
    assert!(delta.reset);
    assert_eq!(
        lease.text().as_deref(),
        Some("install\nstep while offline\n100%\n")
    );
    assert!(!delta.running);
    assert_eq!(harness.server().state.borrow().command_output_subscribes, 2);
}

/// A runtime restored over storage damaged after `paired` saved one environment.
fn restored_after(
    harness: &mut Harness,
    damage: impl FnOnce(&mut Harness),
) -> ClientRuntime<TestPlatform> {
    drop(paired(harness));
    harness.settle();
    damage(harness);
    let restored = runtime(harness);
    assert!(
        harness.run(restored.restore()).is_ok(),
        "restore carries on past a damaged record"
    );
    harness.settle();
    restored
}

/// After damage, the environment can still be removed and a server paired again.
fn still_removable_and_pairable(harness: &mut Harness, client: &ClientRuntime<TestPlatform>) {
    for entry in client.environments() {
        harness.run(client.remove(&entry.id)).unwrap();
    }
    harness.settle();
    assert!(client.environments().is_empty());
    harness.server().state.borrow_mut().undecryptable = None;
    assert_eq!(harness.run(client.pair(pairing())), Ok(environment(ENV)));
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn an_undecryptable_credential_does_not_stop_restore_removal_or_pairing() {
    // Platform review H1: TypeScript quarantines a corrupt catalog and carries on.
    let mut harness = Harness::new(ENV);
    let client = restored_after(&mut harness, |harness| {
        harness.server().state.borrow_mut().undecryptable = Some("connection-credential".into());
    });
    let entries = client.environments();
    assert_eq!(entries.len(), 1, "still listed, so it can be removed");
    harness.advance(5_000);
    assert_ne!(client.environments()[0].state.phase, Phase::Connected);
    still_removable_and_pairable(&mut harness, &client);
}

#[test]
fn a_credential_of_an_unknown_kind_does_not_stop_restore_removal_or_pairing() {
    // A downgrade: an older build reads a credential `_tag` a newer one wrote.
    let mut harness = Harness::new(ENV);
    let client = restored_after(&mut harness, |harness| {
        let platform = harness.platform.clone();
        harness.run(async move {
            let keys = platform
                .list(StorageArea::Secure, "connection-credential".into())
                .await
                .unwrap();
            let id = keys[0].record.clone();
            let record = t3_client::persistence::Record::new(
                "connection-credential",
                None,
                &id,
                1,
                serde_json::json!({"connectionId": id, "credential": {"_tag": "FutureConnectionCredential", "secret": "x"}}),
            );
            platform
                .write(
                    StorageArea::Secure,
                    vec![t3_client::platform::StorageWrite {
                        key: keys[0].clone(),
                        value: Some(record.encode().unwrap()),
                    }],
                )
                .await
                .unwrap();
        });
    });
    assert_eq!(client.environments().len(), 1);
    still_removable_and_pairable(&mut harness, &client);
}

#[test]
fn an_unreadable_catalog_is_quarantined_and_pairing_starts_afresh() {
    let mut harness = Harness::new(ENV);
    let client = restored_after(&mut harness, |harness| {
        let platform = harness.platform.clone();
        harness.run(async move {
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![t3_client::platform::StorageWrite {
                        key: t3_client::platform::StorageKey::new(
                            "connection-catalog",
                            None,
                            "current",
                        ),
                        value: Some(b"{not a catalog".to_vec()),
                    }],
                )
                .await
                .unwrap();
        });
    });
    assert!(client.environments().is_empty());
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Ordinary,
            "connection-catalog-quarantine"
        ),
        1,
        "the unreadable catalog is kept aside, not discarded"
    );
    // Second re-review B1: a crash before the UI showed the notice must not lose it, though the
    // next launch finds nothing wrong itself.
    let relaunched = runtime(&harness);
    harness.run(relaunched.restore()).unwrap();
    harness.settle();
    let notice = relaunched.take_storage_notice().expect("a notice");
    assert!(notice.reset_catalog);
    assert_eq!(relaunched.take_storage_notice(), None);
    harness.settle();
    // Re-review N8: the user is told once.
    let after = runtime(&harness);
    harness.run(after.restore()).unwrap();
    harness.settle();
    assert_eq!(after.take_storage_notice(), None);
    // Re-review N5: nothing can reach these once the catalog is empty, so they go with it.
    for namespace in [
        "connection-credential",
        "connection-profile",
        "authorization.remote-dpop",
    ] {
        assert_eq!(
            saved(&mut harness, StorageArea::Secure, namespace),
            0,
            "{namespace}"
        );
    }
    still_removable_and_pairable(&mut harness, &client);
}

#[test]
fn a_catalog_target_this_build_does_not_know_is_kept_once_with_its_secrets() {
    // Re-review N4: each registry load wrote another copy, and the next save deleted the
    // unknown target's rows, which the copy could then no longer bring back.
    let mut harness = Harness::new(ENV);
    let future_rows = [
        t3_client::platform::StorageKey::new("connection-profile", None, "future-connection"),
        t3_client::platform::StorageKey::new("connection-credential", None, "future-connection"),
        t3_client::persistence::remote_dpop_token_key(&environment("future")),
    ];
    let rows = future_rows.clone();
    let client = restored_after(&mut harness, move |harness| {
        let platform = harness.platform.clone();
        harness.run(async move {
            let key = t3_client::platform::StorageKey::new("connection-catalog", None, "current");
            let bytes = platform
                .get(StorageArea::Ordinary, key.clone())
                .await
                .unwrap()
                .unwrap();
            let mut catalog =
                t3_client::persistence::decode_record::<serde_json::Value>(&bytes, &key, 1)
                    .unwrap()
                    .payload;
            catalog["targets"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({
                    "_tag": "FutureConnectionTarget",
                    "environmentId": "future",
                    "label": "Future",
                    "connectionId": "future-connection",
                }));
            let record = t3_client::persistence::Record::new(
                "connection-catalog",
                None,
                "current",
                1,
                catalog,
            );
            platform
                .write(
                    StorageArea::Ordinary,
                    vec![t3_client::platform::StorageWrite {
                        key,
                        value: Some(record.encode().unwrap()),
                    }],
                )
                .await
                .unwrap();
            platform
                .write(
                    StorageArea::Secure,
                    rows.into_iter()
                        .map(|key| t3_client::platform::StorageWrite {
                            key,
                            value: Some(b"written by a newer build".to_vec()),
                        })
                        .collect(),
                )
                .await
                .unwrap();
        });
    });
    assert_eq!(client.environments().len(), 1);
    // Later launches and loads see the same catalog.
    harness.advance(1_000);
    let again = runtime(&harness);
    harness.run(again.restore()).unwrap();
    harness.settle();
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Ordinary,
            "connection-catalog-quarantine"
        ),
        1,
        "one copy of one catalog"
    );
    // A save (removing the known environment) leaves the unknown target's rows alone.
    harness.run(again.remove(&environment(ENV))).unwrap();
    harness.settle();
    let platform = harness.platform.clone();
    let kept = harness.run(async move {
        let mut kept = 0;
        for key in future_rows {
            kept += usize::from(
                platform
                    .get(StorageArea::Secure, key)
                    .await
                    .unwrap()
                    .is_some(),
            );
        }
        kept
    });
    assert_eq!(kept, 3);
}

#[test]
fn removing_an_environment_leaves_no_copy_of_its_token_in_storage() {
    // Platform review M2: a quarantined import copy held the token after removal.
    use base64::Engine;
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let platform = harness.platform.clone();
    harness.run(async move {
        let raw = serde_json::json!({"credentials":[{"credential":{"token":"paired-bearer"}}]});
        let record = t3_client::persistence::Record::new(
            "quarantine",
            None,
            "legacy-catalog",
            1,
            serde_json::json!({"bytesBase64": base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&raw).unwrap())}),
        );
        platform
            .write(
                StorageArea::Secure,
                vec![t3_client::platform::StorageWrite {
                    key: t3_client::platform::StorageKey::new("quarantine", None, "legacy-catalog"),
                    value: Some(record.encode().unwrap()),
                }],
            )
            .await
            .unwrap();
    });
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    let platform = harness.platform.clone();
    let copies = harness.run(async move {
        let mut copies = Vec::new();
        for area in [StorageArea::Ordinary, StorageArea::Secure] {
            for namespace in [
                "connection-credential",
                "connection-profile",
                "connection-catalog",
                "authorization.remote-dpop",
                "import-backup",
                "quarantine",
                "import-conflict",
                "connection-catalog-quarantine",
            ] {
                for key in platform.list(area, namespace.into()).await.unwrap() {
                    let bytes = platform
                        .get(area, key.clone())
                        .await
                        .unwrap()
                        .unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    let decoded = serde_json::from_slice::<serde_json::Value>(&bytes)
                        .ok()
                        .and_then(|value| {
                            value["payload"]["bytesBase64"].as_str().map(str::to_owned)
                        })
                        .and_then(|value| {
                            base64::engine::general_purpose::STANDARD.decode(value).ok()
                        })
                        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                        .unwrap_or_default();
                    if text.contains("paired-bearer") || decoded.contains("paired-bearer") {
                        copies.push(key);
                    }
                }
            }
        }
        copies
    });
    assert!(copies.is_empty(), "{copies:?}");
}

#[test]
fn one_unreadable_profile_does_not_stop_saving_the_other_environments() {
    // Re-review N2: every save read every profile with `?`, so one undecryptable profile made
    // pairing, toggling and removing any other environment fail.
    let mut harness = Harness::new(ENV);
    drop(paired(&mut harness));
    harness.settle();
    // A second saved environment, whose profile alone becomes unreadable.
    let platform = harness.platform.clone();
    harness.run(async move {
        let mut registry: EnvironmentRegistry<SessionEndpoint> = EnvironmentRegistry::load(
            &platform,
            NetworkStatus::Unknown,
            Time::from_platform(&platform),
        )
        .await
        .unwrap();
        let other = environment("other");
        let id = "bearer:other:https://other.test".to_owned();
        let prepared = t3_client::connection::PreparedRegistration {
            registration: t3_client::environment::EnvironmentRegistration {
                id: other.clone(),
                label: "Other host".into(),
                routes: vec![t3_client::connection::Route {
                    id: id.clone(),
                    environment: other.clone(),
                    mode: ConnectionMode::Remote,
                    http_base: "https://other.test".into(),
                    ws_base: "wss://other.test".into(),
                }],
                enabled: true,
            },
            profile: t3_client::connection::ConnectionProfile::Bearer {
                connection_id: id,
                environment_id: other,
                label: "Other host".into(),
                http_base_url: "https://other.test".into(),
                ws_base_url: "wss://other.test".into(),
                learned: None,
                authorization: None,
                network: None,
            },
            credential: t3_client::connection::ConnectionCredential::Bearer {
                token: t3_client::authorization::Sensitive("other-bearer".into()),
            },
        };
        registry
            .register_prepared(
                &platform,
                prepared,
                false,
                true,
                NetworkStatus::Unknown,
                Time::from_platform(&platform),
            )
            .await
            .unwrap();
    });
    {
        let mut state = harness.server().state.borrow_mut();
        state.undecryptable = Some("connection-profile".into());
        state.undecryptable_record = Some("other".into());
    }
    let client = runtime(&harness);
    harness.run(client.restore()).unwrap();
    harness.settle();
    let entries = client.environments();
    assert_eq!(entries.len(), 2);
    let damaged: Vec<_> = entries.iter().filter(|entry| entry.damaged).collect();
    assert_eq!(damaged.len(), 1, "the user can tell which one");
    assert_eq!(damaged[0].id, environment("other"));
    assert_eq!(
        client.take_storage_notice().map(|notice| notice.damaged),
        Some(vec![environment("other")])
    );

    // Pairing the healthy server again saves every entry.
    assert_eq!(harness.run(client.pair(pairing())), Ok(environment(ENV)));
    // Toggling saves every entry too.
    let platform = harness.platform.clone();
    harness.run(async move {
        let mut registry: EnvironmentRegistry<SessionEndpoint> = EnvironmentRegistry::load(
            &platform,
            NetworkStatus::Unknown,
            Time::from_platform(&platform),
        )
        .await
        .unwrap();
        for enabled in [false, true] {
            registry
                .set_enabled_persisted(
                    &platform,
                    &environment(ENV),
                    enabled,
                    Time::from_platform(&platform),
                )
                .await
                .unwrap();
        }
    });
    // Removing the healthy one keeps the damaged one listed, and removing that works too.
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    assert_eq!(client.environments().len(), 1);
    harness.run(client.remove(&environment("other"))).unwrap();
    harness.settle();
    assert!(client.environments().is_empty());
}

#[test]
fn signing_out_with_a_relay_only_and_a_mixed_environment_saved_together() {
    // Re-review N3: removing the relay-only one saved its own registry, so the stale outer
    // save failed and the mixed environment kept its relay route.
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.server().state.borrow_mut().relay_other_environment = true;
    add_relay_route(&mut harness, &client, "other");
    harness.advance(5_000);
    assert_eq!(client.environments().len(), 2);
    sign_out_relay_host(&mut harness);
    harness.advance(5_000);
    let entries = client.environments();
    assert_eq!(entries.len(), 1, "the relay-only environment is gone");
    assert_eq!(entries[0].id, environment(ENV));
    assert_eq!(
        entries[0]
            .routes
            .iter()
            .map(|route| route.mode.clone())
            .collect::<Vec<_>>(),
        [ConnectionMode::Remote]
    );
    assert_eq!(entries[0].state.phase, Phase::Connected);
    // Round 6: nothing of the signed-out one is left in the store, or comes back.
    harness.advance(60_000);
    assert!(
        !client
            .store()
            .snapshot()
            .environments
            .contains_key(&environment("other"))
    );
}

#[test]
fn config_subscription_delivers_published_palette_updates_to_the_store() {
    use futures::StreamExt;
    use serde_json::json;
    use t3_contracts::rpc::{RpcMethod, WsSubscribeServerConfigRpc};

    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().extra_rpc = Some(std::rc::Rc::new(move |request| {
        if request.tag != WsSubscribeServerConfigRpc::TAG {
            return None;
        }
        let mut events = vec![json!({"version":1, "type":"snapshot", "config":config(ENV)})];
        if request.payload["environmentThemes"] == true {
            events.push(json!({"version":1, "type":"environmentThemesUpdated", "payload":{
                "themes":[{"id":"nightfall","name":"Nightfall","appearance":"dark","canvas":"#1a1b26","accent":"#7aa2f7"}]
            }}));
        }
        Some(t3_rpc::HandlerOutput::Stream(
            futures::stream::once(async move { Ok(events) })
                .chain(futures::stream::pending())
                .boxed_local(),
        ))
    }));
    let client = paired(&mut harness);
    let store = client.store().snapshot();
    let config = store.environments[&environment(ENV)]
        .config
        .as_ref()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&config.environment_themes).unwrap()[0]["id"],
        "nightfall",
        "the server publishes palette events only to clients that requested them"
    );
}

#[test]
fn config_subscription_requests_exactly_the_four_web_client_options() {
    use serde_json::json;
    use t3_contracts::rpc::{RpcMethod, WsSubscribeServerConfigRpc};
    let mut harness = Harness::new(ENV);
    let _client = paired(&mut harness);
    let server = harness.server();
    let calls = server.state.borrow();
    let options = calls
        .rpc_calls
        .iter()
        .find(|(tag, _)| tag == WsSubscribeServerConfigRpc::TAG)
        .expect("production config subscription");
    assert_eq!(
        options.1,
        json!({
            "environmentThemes": true,
            "usageLimitSources": true,
            "usageLimitsCommand": true,
            "workspaceSnapshotsOnDemand": true
        })
    );
}

#[test]
fn a_malformed_config_chunk_resubscribes_on_the_same_socket() {
    // WP5: the runtime's config job ended on a chunk failure, which replaced a healthy session.
    use futures::StreamExt;
    use t3_contracts::rpc::RpcMethod;
    let mut harness = Harness::new(ENV);
    let failed = std::rc::Rc::new(std::cell::Cell::new(false));
    let seen = failed.clone();
    harness.server().state.borrow_mut().extra_rpc = Some(std::rc::Rc::new(move |request| {
        if request.tag != t3_contracts::rpc::WsSubscribeServerConfigRpc::TAG || seen.replace(true) {
            return None;
        }
        Some(t3_rpc::HandlerOutput::Stream(
            futures::stream::iter([Ok(vec![serde_json::json!({"version": 1, "type": "bogus"})])])
                .chain(futures::stream::pending())
                .boxed_local(),
        ))
    }));
    let client = paired(&mut harness);
    harness.advance(5_000);
    assert!(failed.get(), "the malformed chunk was served");
    assert_eq!(harness.server().state.borrow().sockets_opened, 1);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn announced_direct_addresses_are_learned_for_that_environment_except_unsafe_ones() {
    // A learned route comes from the server's own config, so each announced address is checked
    // as TypeScript's `mergeLearnedRoutes` does before it can carry this environment's token.
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().direct_endpoints = Some(serde_json::json!([
        // Loopback names whichever device opens it, never the server.
        {"kind": "lan", "httpBaseUrl": "http://127.0.0.1:3773/"},
        // Plain HTTP would carry a token that was paired over HTTPS.
        {"kind": "lan", "httpBaseUrl": "http://192.168.1.20:3773/"},
        {"kind": "lan", "httpBaseUrl": "ftp://192.168.1.20/"},
        {"kind": "tailnet", "httpBaseUrl": "https://box.example.ts.net/"},
    ]));
    let client = paired(&mut harness);
    harness.advance(1_000);
    let platform = harness.platform.clone();
    let routes = harness.run(async move {
        let registry: EnvironmentRegistry<SessionEndpoint> = EnvironmentRegistry::load(
            &platform,
            NetworkStatus::Unknown,
            Time::from_platform(&platform),
        )
        .await
        .unwrap();
        registry
            .get(&environment(ENV))
            .unwrap()
            .registration()
            .routes
            .clone()
    });
    let paired_route = routes
        .iter()
        .find(|route| !route.id.starts_with("learned:"))
        .unwrap()
        .id
        .clone();
    let learned: Vec<_> = routes
        .iter()
        .filter(|route| route.id.starts_with("learned:"))
        .collect();
    assert_eq!(learned.len(), 1, "{routes:?}");
    assert_eq!(learned[0].http_base, "https://box.example.ts.net/");
    // It borrows the paired credential by id, for this environment only.
    assert_eq!(
        learned[0].id,
        format!("learned:{ENV}:https://box.example.ts.net@{paired_route}")
    );
    let learned_id = learned[0].id.clone();
    let platform = harness.platform.clone();
    let id = learned_id.clone();
    let profile = harness.run(async move {
        t3_client::persistence::load_record::<serde_json::Value>(
            &platform,
            StorageArea::Secure,
            &t3_client::platform::StorageKey::new("connection-profile", None, &id),
            1,
        )
        .await
        .unwrap()
        .unwrap()
        .payload
    });
    assert_eq!(profile["learned"], true);
    assert_eq!(profile["network"], "tailscale");
    assert_eq!(profile["environmentId"], ENV);
    // Removing the environment removes what it announced.
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    let platform = harness.platform.clone();
    let left = harness.run(async move {
        platform
            .get(
                StorageArea::Secure,
                t3_client::platform::StorageKey::new("connection-profile", None, &learned_id),
            )
            .await
            .unwrap()
    });
    assert_eq!(left, None);
}

/// Removal ends everything that writes the environment into the store before clearing it: a
/// "remove from this device" must not leave, or bring back, its config or connection state.
fn removed_and_stays_removed(harness: &mut Harness, client: &ClientRuntime<TestPlatform>) {
    harness.run(client.remove(&environment(ENV))).unwrap();
    harness.settle();
    let removed = |client: &ClientRuntime<TestPlatform>| {
        !client
            .store()
            .snapshot()
            .environments
            .contains_key(&environment(ENV))
    };
    assert!(removed(client), "cleared by remove");
    // Long enough for any surviving supervisor to reconnect and write again.
    harness.advance(120_000);
    assert!(removed(client), "nothing brought it back");
    assert!(client.environments().is_empty());
}

#[test]
fn a_removed_environment_does_not_come_back_into_the_store() {
    // Connection lane, round 6: after `remove`, the store held the environment again, with its
    // config, a connection state and a second session.
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    harness.advance(5_000);
    assert!(
        client
            .store()
            .snapshot()
            .environments
            .get(&environment(ENV))
            .is_some_and(|state| state.config.is_some())
    );
    removed_and_stays_removed(&mut harness, &client);
}

#[test]
fn an_environment_removed_while_it_reconnects_does_not_come_back_into_the_store() {
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    harness.advance(5_000);
    harness.server().state.borrow_mut().refuse_sockets = true;
    harness.server().hang_up();
    harness.advance(2_000);
    assert_ne!(client.environments()[0].state.phase, Phase::Connected);
    harness.server().state.borrow_mut().refuse_sockets = false;
    removed_and_stays_removed(&mut harness, &client);
}

#[test]
fn first_run_does_not_choose_the_first_remote_computer_as_primary() {
    use t3_client::view_logic::onboarding::FirstRunDecision;
    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    harness.run(client.restore()).unwrap();
    harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    assert!(client.settings().primary_environment().is_none());
    let status = client.first_run().snapshot();
    assert!(status.target.is_none());
    assert_eq!(status.gate.decision, FirstRunDecision::App);
    assert!(!status.persist_completion);
}

#[test]
fn first_run_completion_merges_the_durable_settings_read_for_the_write() {
    use t3_client::{
        persistence::{Record, decode_record},
        platform::{StorageKey, StorageWrite},
    };
    use t3_contracts::settings::ClientSettingsSchema;

    let mut harness = Harness::new(ENV);
    let client = runtime(&harness);
    harness.run(client.restore()).unwrap();
    harness.settle();
    let preferences = client.composer_preferences();
    assert!(preferences.snapshot().confirm_thread_delete);
    let platform = harness.platform.clone();
    let gate = client.first_run();
    harness.run(async move {
        let key = StorageKey::new("client-settings", None, "t3code:client-settings:v1");
        let external = ClientSettingsSchema {
            confirm_thread_delete: false,
            onboarding_completed_at: Some("2001-01-01T00:00:00Z".into()),
            ..Default::default()
        };
        let record = Record::new("client-settings", None, key.record.clone(), 1, external);
        platform
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: key.clone(),
                    value: Some(record.encode().unwrap()),
                }],
            )
            .await
            .unwrap();
        assert!(preferences.snapshot().confirm_thread_delete);
        gate.complete().await.unwrap();
        let bytes = platform
            .get(StorageArea::Ordinary, key.clone())
            .await
            .unwrap()
            .unwrap();
        let saved = decode_record::<ClientSettingsSchema>(&bytes, &key, 1)
            .unwrap()
            .payload;
        assert!(
            !saved.confirm_thread_delete,
            "completion overwrote another writer's edit"
        );
        assert_eq!(
            saved.onboarding_completed_at.as_deref(),
            Some("2001-01-01T00:00:00Z")
        );
        assert_eq!(preferences.snapshot().as_ref(), &saved);
    });
}

// A Local route comes from the host, never from a stored remote pairing.
#[cfg(feature = "testing")]
#[test]
fn first_run_policy_waits_for_the_servers_bootstrap_provenance() {
    use futures::{StreamExt, channel::mpsc};
    use serde_json::json;
    use t3_contracts::rpc::{
        RpcMethod, WsOrchestrationV2SubscribeShellRpc, WsSubscribeServerLifecycleRpc,
    };
    let mut harness = Harness::new(ENV);
    let (events, receiver) = mpsc::unbounded();
    let receiver = std::cell::RefCell::new(Some(receiver));
    let server = harness.server();
    server
        .state
        .borrow_mut()
        .extra_methods
        .push((WsSubscribeServerLifecycleRpc::TAG, t3_rpc::CallKind::Stream));
    server.state.borrow_mut().extra_rpc = Some(std::rc::Rc::new(move |request| {
        if request.tag == WsSubscribeServerLifecycleRpc::TAG {
            return Some(t3_rpc::HandlerOutput::Stream(
                receiver.borrow_mut().take()?.boxed_local(),
            ));
        }
        if request.tag == WsOrchestrationV2SubscribeShellRpc::TAG {
            let mut shell = shell_snapshot(&[]);
            shell["projects"] = json!([]);
            return Some(t3_rpc::HandlerOutput::Stream(
                futures::stream::iter([Ok(vec![
                    json!({"kind":"snapshot","snapshot":shell}),
                    json!({"kind":"synchronized"}),
                ])])
                .chain(futures::stream::pending())
                .boxed_local(),
            ));
        }
        None
    }));
    let client = runtime(&harness);
    harness.run(client.restore()).unwrap();
    let primary = harness.run(client.pair(pairing())).unwrap();
    client.supply_test_primary_route(&primary);
    harness.settle();
    assert!(!client.route_policy().unwrap().first_run);
    let observed = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let recorder = observed.clone();
    let mut changes = client.first_run().watch();
    harness.spawn(async move {
        while let Some(next) = changes.next().await {
            recorder.borrow_mut().push(next);
        }
    });
    harness.settle();
    assert!(!observed.borrow().last().unwrap().gate.stalled);
    harness.advance(4000);
    assert!(observed.borrow().last().unwrap().gate.stalled);
    for status in ["pending", "complete"] {
        events.unbounded_send(Ok(vec![json!({"type":"welcome","version":1,"sequence":1,"payload":{"environment":config(ENV)["environment"],"cwd":"/workspace/project","projectName":"Project","bootstrapStatus":status}})])).unwrap();
        harness.settle();
        assert_eq!(
            client.route_policy().unwrap().first_run,
            status == "complete"
        );
    }
    assert_eq!(
        observed.borrow().last().unwrap().gate.decision,
        t3_client::view_logic::onboarding::FirstRunDecision::Wizard
    );
    let id = environment(ENV);
    let generation = client.store().snapshot().environments[&id].session;
    client.store().set_welcome(&id, generation, None);
    harness.settle();
    assert!(
        client.route_policy().unwrap().first_run,
        "temporary loss of provenance must hold the wizard"
    );
    let first_run = client.first_run();
    harness
        .run(async move { first_run.complete().await })
        .unwrap();
    assert!(!client.route_policy().unwrap().first_run);
}

#[test]
fn local_codex_setup_installs_before_sign_in_and_ignores_other_flows() {
    use futures::{FutureExt, StreamExt};
    use serde_json::{Value, json};
    use std::{cell::RefCell, rc::Rc};
    use t3_contracts::{
        provider_instance::ProviderInstanceId,
        rpc::{
            RpcMethod, WsProviderAuthStartRpc, WsProviderAuthSubscribeRpc,
            WsProviderInstallStartRpc, WsProviderInstallSubscribeRpc,
        },
    };
    use t3_rpc::{CallKind, Exit, HandlerOutput};
    let mut harness = Harness::new(ENV);
    let calls = Rc::new(RefCell::new(Vec::new()));
    let seen = calls.clone();
    let install = |phase: &str, operation: Option<&str>, version: Option<&str>| {
        json!({
            "driver":"codex", "operationId":operation, "phase":phase, "downloadedBytes":0,
            "totalBytes":null, "version":"1", "installedVersion":version, "canRemove":false, "message":null
        })
    };
    let auth = |phase: &str, flow: &str, page: Option<&str>| {
        json!({
            "instanceId":"codex","phase":phase,"flowId":flow,"authorizationUrl":page,"expiresAt":null,"message":null
        })
    };
    let target = "https://example.test/sign-in";
    {
        let mut server = harness.server().state.borrow_mut();
        server.extra_methods.extend([
            (WsProviderInstallStartRpc::TAG, CallKind::Unary),
            (WsProviderInstallSubscribeRpc::TAG, CallKind::Stream),
            (WsProviderAuthStartRpc::TAG, CallKind::Unary),
            (WsProviderAuthSubscribeRpc::TAG, CallKind::Stream),
        ]);
        server.extra_rpc = Some(Rc::new(move |request| {
            let unary = |answer: Value| {
                HandlerOutput::Unary(async move { Exit::success(answer) }.boxed_local())
            };
            let stream = |answers: Vec<Value>| {
                HandlerOutput::Stream(
                    futures::stream::iter(answers.into_iter().map(|v| Ok(vec![v])))
                        .chain(futures::stream::pending())
                        .boxed_local(),
                )
            };
            let result = match request.tag.as_str() {
                WsProviderInstallSubscribeRpc::TAG => stream(vec![
                    install("idle", None, None),
                    install("failed", Some("old"), None),
                    install("succeeded", Some("setup"), Some("1")),
                ]),
                WsProviderInstallStartRpc::TAG => {
                    unary(install("downloading", Some("setup"), None))
                }
                WsProviderAuthStartRpc::TAG => unary(auth("starting", "new", None)),
                WsProviderAuthSubscribeRpc::TAG => stream(vec![
                    auth("waiting", "old", Some("https://example.test/old")),
                    auth("waiting", "new", Some(target)),
                ]),
                _ => return None,
            };
            seen.borrow_mut().push(request.tag.clone());
            Some(result)
        }));
    }
    let client = runtime(&harness);
    let id = harness
        .run(client.pair(PairingInput {
            pairing_url: Some("http://127.0.0.1/pair#token=pairing-token".into()),
            ..PairingInput::default()
        }))
        .unwrap();
    harness.settle();
    client
        .client(&id)
        .unwrap()
        .session()
        .unwrap()
        .update_grants(t3_client::permissions::SessionGrants {
            valid: true,
            scopes: ["providers:manage".to_owned()].into_iter().collect(),
        });
    let mut cfg = config(ENV);
    cfg["settings"] =
        serde_json::to_value(t3_contracts::settings::ServerSettings::default()).unwrap();
    cfg["settings"]["providerInstances"]["codex"] =
        json!({"driver":"codex","enabled":true,"config":{"setupMode":"managed"}});
    cfg["providers"] = json!([{"instanceId":"codex","driver":"codex","enabled":true,"installed":false,"version":null,
        "status":"ready","auth":{"status":"unauthenticated"},"checkedAt":"2026-08-23T00:00:00.000Z",
        "setup":{"canAuthenticate":true,"canInstall":true},"models":[],"slashCommands":[],"skills":[]}]);
    let generation = client.store().snapshot().environments[&id].session;
    assert!(
        client
            .store()
            .set_config(&id, generation, serde_json::from_value(cfg).unwrap())
    );
    let first_run = client.first_run();
    let page = harness
        .run(async move {
            first_run
                .sign_in_page(&id, ProviderInstanceId("codex".into()), None)
                .await
        })
        .unwrap();
    assert_eq!(page, target);
    assert_eq!(
        *calls.borrow(),
        [
            WsProviderInstallSubscribeRpc::TAG,
            WsProviderInstallStartRpc::TAG,
            WsProviderAuthStartRpc::TAG,
            WsProviderAuthSubscribeRpc::TAG
        ]
    );
}

/// A managed sign-in is bound to the session it was asked on: once that session is replaced it
/// is refused before anything is sent.
#[test]
fn a_managed_sign_in_asked_before_a_reconnect_sends_nothing() {
    use futures::FutureExt;
    use std::{cell::RefCell, rc::Rc};
    use t3_contracts::provider_instance::ProviderInstanceId;
    let mut harness = Harness::new(ENV);
    let calls = Rc::new(RefCell::new(Vec::<String>::new()));
    let seen = calls.clone();
    harness.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        seen.borrow_mut().push(request.tag.clone());
        None
    }));
    // Allowed to manage providers, so only the session binding refuses it.
    harness.server().state.borrow_mut().permissions = Some(vec![
        "orchestration:read".into(),
        "orchestration:operate".into(),
        "providers:manage".into(),
    ]);
    let client = runtime(&harness);
    let id = harness
        .run(client.pair(PairingInput {
            pairing_url: Some("http://127.0.0.1/pair#token=pairing-token".into()),
            ..PairingInput::default()
        }))
        .unwrap();
    harness.settle();
    let page = client
        .first_run()
        .sign_in_page(&id, ProviderInstanceId("codex".into()), None);
    harness.run(client.reconnect(&id)).unwrap();
    harness.settle();
    let result = harness.run(page.map(|result| result.map(drop)));
    assert!(
        matches!(result, Err(t3_client::ClientError::SessionChanged)),
        "{result:?}"
    );
    let sent = calls.borrow();
    assert!(
        !sent.iter().any(|tag| tag.starts_with("provider.")),
        "{sent:?}"
    );
}

/// A sign-in that turns managed setup on first is bound as it is asked for: once that session
/// is replaced, not even the setup is saved.
#[test]
fn a_sign_in_turning_on_managed_setup_asked_before_a_reconnect_saves_nothing() {
    use futures::{FutureExt, StreamExt};
    use serde_json::json;
    use std::{cell::RefCell, rc::Rc};
    use t3_contracts::{
        provider_instance::ProviderInstanceId,
        rpc::{RpcMethod, WsServerUpdateSettingsRpc, WsSubscribeServerConfigRpc},
    };
    use t3_rpc::HandlerOutput;
    let mut harness = Harness::new(ENV);
    let calls = Rc::new(RefCell::new(Vec::<String>::new()));
    let seen = calls.clone();
    // Codex on the existing CLI, able to sign in with ChatGPT.
    let mut served = config(ENV);
    served["settings"] =
        serde_json::to_value(t3_contracts::settings::ServerSettings::default()).unwrap();
    served["providers"] = json!([{"instanceId":"codex","driver":"codex","enabled":true,
        "installed":true,"version":"1.0.0","status":"warning","auth":{"status":"unauthenticated"},
        "checkedAt":"2026-08-23T00:00:00.000Z","setup":{"canAuthenticate":true,"canInstall":false},
        "models":[],"slashCommands":[],"skills":[]}]);
    {
        let mut server = harness.server().state.borrow_mut();
        server.permissions = Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
            "providers:manage".into(),
            "settings:write".into(),
        ]);
        server.extra_rpc = Some(Rc::new(move |request| {
            seen.borrow_mut().push(request.tag.clone());
            (request.tag == WsSubscribeServerConfigRpc::TAG).then(|| {
                let snapshot = json!({"version":1,"type":"snapshot","config":served.clone()});
                HandlerOutput::Stream(
                    futures::stream::once(async move { Ok(vec![snapshot]) })
                        .chain(futures::stream::pending())
                        .boxed_local(),
                )
            })
        }));
    }
    let client = runtime(&harness);
    let id = harness
        .run(client.pair(PairingInput {
            pairing_url: Some("http://127.0.0.1/pair#token=pairing-token".into()),
            ..PairingInput::default()
        }))
        .unwrap();
    harness.settle();
    let page = client
        .first_run()
        .managed_sign_in_page(&id, ProviderInstanceId("codex".into()));
    harness.run(client.reconnect(&id)).unwrap();
    harness.settle();
    let result = harness.run(page.map(|result| result.map(drop)));
    assert!(
        matches!(result, Err(t3_client::ClientError::SessionChanged)),
        "{result:?}"
    );
    let sent = calls.borrow();
    assert!(
        !sent
            .iter()
            .any(|tag| tag.starts_with("provider.") || tag == WsServerUpdateSettingsRpc::TAG),
        "{sent:?}"
    );
}

#[test]
fn settings_route_removal_disconnects_only_the_saved_ssh_target_after_commit() {
    use t3_client::services::settings::SavedRouteEdit;
    let mut harness = Harness::new(ENV);
    let client = paired(&mut harness);
    let id = environment(ENV);
    harness
        .run(client.pair_ssh(SshPairingInput {
            target: serde_json::from_value(ssh_target("box")).unwrap(),
            label: None,
            expected_environment: Some(id.clone()),
        }))
        .unwrap();
    harness.settle();
    let routes = client.environments()[0].routes.clone();
    let ssh = routes
        .iter()
        .find(|r| r.mode == ConnectionMode::Ssh)
        .unwrap()
        .id
        .clone();
    let order = routes.iter().map(|r| r.id.clone()).collect::<Vec<_>>();
    assert_eq!(order.len(), 2);
    let mut stale = order.clone();
    stale.reverse();
    assert!(
        harness
            .run(client.edit_saved_routes(id.clone(), stale, SavedRouteEdit::Remove(ssh.clone())))
            .is_err()
    );
    assert!(
        !harness
            .server()
            .state
            .borrow()
            .ssh
            .iter()
            .any(|event| event == "disconnect box")
    );
    harness.server().state.borrow_mut().refuse_catalog_save = true;
    assert!(
        harness
            .run(client.edit_saved_routes(
                id.clone(),
                order.clone(),
                SavedRouteEdit::Remove(ssh.clone())
            ))
            .is_err()
    );
    assert!(
        !harness
            .server()
            .state
            .borrow()
            .ssh
            .iter()
            .any(|event| event == "disconnect box")
    );
    harness.server().state.borrow_mut().refuse_catalog_save = false;
    harness
        .run(client.edit_saved_routes(id, order, SavedRouteEdit::Remove(ssh)))
        .unwrap();
    harness.settle();
    assert_eq!(route_modes(&client), [ConnectionMode::Remote]);
    assert_eq!(
        harness
            .server()
            .state
            .borrow()
            .ssh
            .iter()
            .filter(|event| event.as_str() == "disconnect box")
            .count(),
        1
    );
}

#[test]
fn settings_security_route_address_never_contains_url_credentials() {
    let route = t3_client::connection::Route {
        id: "direct".into(),
        environment: environment(ENV),
        mode: ConnectionMode::Remote,
        http_base:
            "https://username:pw@server.test:444/private?token=private-query#private-fragment"
                .into(),
        ws_base: String::new(),
    };
    assert_eq!(
        t3_client::services::settings::saved_route_address(&route).as_deref(),
        Some("https://server.test:444")
    );
}

#[test]
fn settings_diagnosis_sanitizes_the_rendered_snapshot_and_copied_facts() {
    use t3_client::connection::{
        ConnectionFailure, ConnectionHop, FailureCause, FailureKind, connection_diagnosis_text,
    };
    let mut host = Harness::new(ENV);
    let client = paired(&mut host);
    let id = environment(ENV);
    for (code, expected) in [
        ("untrusted-marker", "<code>"),
        ("a", "<code>"),
        ("ABCD-2345", "ABCD-2345"),
    ] {
        let mut failure = ConnectionFailure::new(FailureKind::ApprovalPending, "error-marker");
        failure.hop = Some(ConnectionHop::Server);
        failure.cause = Some(FailureCause::ApprovalPending);
        failure.trace_id = Some("trace-marker".into());
        failure.verification_code = Some(code.into());
        let mut state = client.environments()[0].state.clone();
        state.phase = Phase::Blocked;
        state.last_failure = Some(failure);
        client.store().set_connection(id.clone(), state);
        let diagnosis = client.settings_diagnosis(&id, None).unwrap();
        assert!(
            diagnosis.steps.iter().any(|s| s
                == &format!("Or run `t3 auth connect-device approve {expected}` on Fake host."))
        );
        assert!(
            !diagnosis
                .facts
                .iter()
                .any(|(label, _)| matches!(label.as_str(), "Error" | "Trace ID"))
        );
        let report = connection_diagnosis_text("Fake host", &diagnosis);
        for marker in ["untrusted-marker", "error-marker", "trace-marker"] {
            assert!(!report.contains(marker));
        }
        assert!(report.contains("Route: Direct"));
    }
}

#[test]
fn access_only_host_blocks_readiness_on_pair_and_reconnect() {
    for advertised_access_only in [true, false] {
        let mut h = Harness::new(ENV);
        if advertised_access_only {
            h.server().state.borrow_mut().permissions =
                Some(vec!["access:read".into(), "access:write".into()]);
        }
        // A stale advertised grant must yield the same result as an accurate one.
        let denied = serde_json::json!({"_tag":"EnvironmentAuthorizationError",
            "requiredScope":"orchestration:read","message":"Permission denied."});
        h.server().state.borrow_mut().rpc_script.insert(
            "server.getConfig".into(),
            [Err(denied.clone()), Err(denied)].into(),
        );
        let client = runtime(&h);
        let id = h.run(client.pair(pairing())).unwrap();
        for attempt in 0..2 {
            if attempt == 1 {
                h.run(client.reconnect(&id)).unwrap();
            }
            h.settle();
            let state = &client.environments()[0].state;
            assert_eq!(state.phase, Phase::Blocked, "{state:?}");
            assert_eq!(
                state.last_failure.as_ref().unwrap().kind,
                t3_client::connection::FailureKind::Permission
            );
            let failure = state.last_failure.as_ref().unwrap();
            assert_eq!(failure.detail, "Permission denied.");
            assert_eq!(
                failure.hop,
                Some(t3_client::connection::ConnectionHop::Server)
            );
            assert!(client.store().shared_shell(&id).is_none());
        }
        let reads = h
            .server()
            .state
            .borrow()
            .rpc_calls
            .iter()
            .filter(|(tag, _)| tag == "server.getConfig")
            .count();
        assert_eq!(reads, 2);
    }
}

fn moved_relay_endpoint(http: &str, ws: &str) -> serde_json::Value {
    serde_json::json!({"httpBaseUrl": http, "wsBaseUrl": ws, "providerKind": "cloudflare_tunnel"})
}

#[test]
fn relay_review_blocks_a_different_bootstrap_origin_before_sending_credentials() {
    for (http, ws) in [
        ("https://unreviewed.test", "wss://server.test"),
        (ORIGIN, "wss://unreviewed.test"),
    ] {
        let mut harness = Harness::new(ENV);
        harness.server().state.borrow_mut().signed_in = true;
        let client = relay_runtime(&harness);
        harness.run(client.restore()).unwrap();
        let review = client.relay_route_review(&environment(ENV)).unwrap();
        assert_eq!(review.http_origin(), ORIGIN);
        harness.server().state.borrow_mut().relay_connect_endpoint =
            Some(moved_relay_endpoint(http, ws));
        harness
            .run(client.add_reviewed_relay_environment(review))
            .unwrap();
        harness.advance(5_000);
        assert!(
            !harness
                .server()
                .state
                .borrow()
                .http
                .iter()
                .any(|path| path == "/oauth/token")
        );
        assert_ne!(client.environments()[0].state.phase, Phase::Connected);
    }
}

#[test]
fn relay_review_survives_restart_and_requires_confirmation_for_new_origins() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    drop(client);
    harness.settle();

    let platform = harness.platform.clone();
    harness.run(async move {
        platform
            .write(
                StorageArea::Secure,
                vec![t3_client::platform::StorageWrite {
                    key: t3_client::persistence::remote_dpop_token_key(&environment(ENV)),
                    value: None,
                }],
            )
            .await
            .unwrap();
    });
    {
        let mut state = harness.server().state.borrow_mut();
        state.relay_listed_endpoint = Some(moved_relay_endpoint(
            "https://moved.test",
            "wss://moved.test",
        ));
        state.environment_requests.clear();
    }
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert!(
        harness
            .server()
            .state
            .borrow()
            .environment_requests
            .iter()
            .all(|(host, _)| host != "moved.test")
    );
    assert_ne!(restored.environments()[0].state.phase, Phase::Connected);
    let review = restored.relay_route_review(&environment(ENV)).unwrap();
    harness
        .run(restored.add_reviewed_relay_environment(review))
        .unwrap();
    harness.advance(5_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
    assert!(
        harness
            .server()
            .state
            .borrow()
            .environment_requests
            .iter()
            .any(|(host, path)| host == "moved.test" && path == "/oauth/token")
    );
}

#[test]
fn relay_review_rejects_stale_discovery_for_the_same_account() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    harness.server().state.borrow_mut().relay_listed_endpoint = Some(moved_relay_endpoint(
        "https://moved.test",
        "wss://moved.test",
    ));
    harness.run(client.refresh_relay());
    assert_eq!(
        client
            .relay_route_review(&environment(ENV))
            .unwrap()
            .http_origin(),
        "https://moved.test"
    );
    assert!(matches!(
        harness.run(client.add_reviewed_relay_environment(review)),
        Err(t3_client::ClientError::SessionChanged)
    ));
    assert!(client.environments().is_empty());
}

#[test]
fn relay_review_excludes_spoofed_or_oversized_identity_text() {
    for text in [
        "Fake\nHTTP endpoint".into(),
        "Machine\u{202E}exe".into(),
        "Machine\u{200B}hidden".into(),
        "Machine\u{FE0F}hidden".into(),
        "p".repeat(1024),
    ] {
        let check = |id: &str, label: &str| {
            let mut harness = Harness::new(id);
            {
                let mut state = harness.server().state.borrow_mut();
                state.signed_in = true;
                state.relay_listed_label = Some(label.into());
            }
            let target = environment(id);
            let client = relay_runtime(&harness);
            harness.run(client.restore()).unwrap();
            assert!(client.relay_environments().unwrap().listed);
            client
                .relay_route_review(&target)
                .map(|review| review.label().to_owned())
        };
        // An ID that could mislead is not listed; a label that could is replaced by the ID.
        assert_eq!(check(&text, "Fake host"), None);
        assert_eq!(check(ENV, &text).as_deref(), Some(ENV));
    }
}

#[test]
fn relay_review_keeps_the_saved_label_when_adding_a_fallback() {
    let mut harness = Harness::new(ENV);
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    let saved = client.environments()[0].label.clone();
    {
        let mut state = harness.server().state.borrow_mut();
        state.signed_in = true;
        state.relay_listed_label = Some("Relay label".into());
    }
    harness
        .platform
        .fake
        .emit(t3_client::platform::PlatformEvent::CredentialsChanged);
    harness.settle();
    harness.run(client.refresh_relay());
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    // The review names what will be saved, not what the relay lists.
    assert_eq!(review.label(), saved);
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
    assert_eq!(client.environments()[0].label, saved);
    assert_eq!(
        route_modes(&client),
        [ConnectionMode::Remote, ConnectionMode::Relay]
    );
}

#[test]
fn relay_review_host_sign_out_disposes_the_route_and_its_secure_credentials() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    harness
        .run(client.add_reviewed_relay_environment(review))
        .unwrap();
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    for namespace in ["authorization.relay-dpop", "authorization.remote-dpop"] {
        assert_eq!(saved(&mut harness, StorageArea::Secure, namespace), 1);
    }
    sign_out_relay_host(&mut harness);
    assert!(client.environments().is_empty());
    assert_eq!(harness.server().state.borrow().sockets_open, 0);
    for namespace in ["authorization.relay-dpop", "authorization.remote-dpop"] {
        assert_eq!(saved(&mut harness, StorageArea::Secure, namespace), 0);
    }
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    assert!(restored.environments().is_empty());
}

#[test]
fn relay_review_rejects_a_cached_token_for_an_unreviewed_origin() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    drop(client);
    harness.settle();

    let platform = harness.platform.clone();
    harness.run(async move {
        let key = t3_client::persistence::remote_dpop_token_key(&environment(ENV));
        let bytes = platform
            .get(StorageArea::Secure, key.clone())
            .await
            .unwrap()
            .unwrap();
        let mut record =
            t3_client::persistence::decode_record::<serde_json::Value>(&bytes, &key, 1).unwrap();
        record.payload["endpoint"] =
            moved_relay_endpoint("https://cached.test", "wss://cached.test");
        platform
            .write(
                StorageArea::Secure,
                vec![t3_client::platform::StorageWrite {
                    key,
                    value: Some(record.encode().unwrap()),
                }],
            )
            .await
            .unwrap();
    });
    harness
        .server()
        .state
        .borrow_mut()
        .environment_requests
        .clear();

    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
    let state = harness.server().state.borrow();
    assert!(
        state
            .environment_requests
            .iter()
            .all(|(origin, _)| origin != "cached.test")
    );
    assert!(
        state
            .environment_requests
            .iter()
            .any(|(origin, path)| origin == "server.test" && path == "/oauth/token")
    );
}

fn requested_hosts(harness: &Harness) -> Vec<String> {
    harness
        .server()
        .state
        .borrow()
        .environment_requests
        .iter()
        .map(|(host, _)| host.clone())
        .collect()
}

/// Rewrites the saved relay target's `reviewedRelayOrigins`: removes it, or puts `replace` there.
fn rewrite_saved_relay_origins(harness: &mut Harness, replace: Option<serde_json::Value>) {
    let platform = harness.platform.clone();
    harness.run(async move {
        let key = t3_client::platform::StorageKey::new("connection-catalog", None, "current");
        let bytes = platform
            .get(StorageArea::Ordinary, key.clone())
            .await
            .unwrap()
            .unwrap();
        let mut catalog =
            t3_client::persistence::decode_record::<serde_json::Value>(&bytes, &key, 1)
                .unwrap()
                .payload;
        for target in catalog["targets"].as_array_mut().unwrap() {
            if target["_tag"] == "RelayConnectionTarget" {
                let target = target.as_object_mut().unwrap();
                match &replace {
                    None => {
                        target.remove("reviewedRelayOrigins");
                    }
                    Some(origins) => {
                        target.insert("reviewedRelayOrigins".into(), origins.clone());
                    }
                }
            }
        }
        let record =
            t3_client::persistence::Record::new("connection-catalog", None, "current", 1, catalog);
        platform
            .write(
                StorageArea::Ordinary,
                vec![t3_client::platform::StorageWrite {
                    key,
                    value: Some(record.encode().unwrap()),
                }],
            )
            .await
            .unwrap();
    });
}

#[test]
fn relay_review_a_saved_route_without_reviewed_origins_never_connects_even_with_a_cached_token() {
    for replace in [
        None,
        Some(
            serde_json::json!({"httpOrigin": "http://server.test", "socketOrigin": "wss://server.test"}),
        ),
        Some(
            serde_json::json!({"httpOrigin": "https://unreviewed.test", "socketOrigin": "wss://unreviewed.test"}),
        ),
    ] {
        let mut harness = Harness::new(ENV);
        harness.server().state.borrow_mut().signed_in = true;
        let client = relay_runtime(&harness);
        harness.run(client.restore()).unwrap();
        add_relay_route(&mut harness, &client, ENV);
        harness.advance(5_000);
        assert_eq!(client.environments()[0].state.phase, Phase::Connected);
        drop(client);
        harness.settle();
        rewrite_saved_relay_origins(&mut harness, replace.clone());
        assert_eq!(
            saved(
                &mut harness,
                StorageArea::Secure,
                "authorization.remote-dpop"
            ),
            1,
            "the cached token is what the guard has to refuse"
        );
        harness
            .server()
            .state
            .borrow_mut()
            .environment_requests
            .clear();

        let restored = relay_runtime(&harness);
        harness.run(restored.restore()).unwrap();
        harness.advance(5_000);
        let entry = &restored.environments()[0];
        assert_ne!(entry.state.phase, Phase::Connected, "{replace:?}");
        assert!(
            requested_hosts(&harness).is_empty(),
            "{replace:?}: {:?}",
            requested_hosts(&harness)
        );
        let review = restored.relay_route_review(&environment(ENV)).unwrap();
        harness
            .run(restored.add_reviewed_relay_environment(review))
            .unwrap();
        harness.advance(5_000);
        assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
    }
}

/// The name the review shows for an environment the relay lists under `label`.
fn listed_name(label: &str) -> String {
    let mut harness = Harness::new(ENV);
    {
        let mut state = harness.server().state.borrow_mut();
        state.signed_in = true;
        state.relay_listed_label = Some(label.into());
    }
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    assert!(
        client.relay_environments().unwrap().listed,
        "{}",
        label.escape_unicode()
    );
    client
        .relay_route_review(&environment(ENV))
        .unwrap_or_else(|| panic!("hidden: {}", label.escape_unicode()))
        .label()
        .to_owned()
}

#[test]
fn relay_review_lists_ordinary_labels_that_use_joiners_and_variation_selectors() {
    for label in [
        "\u{1F468}\u{200D}\u{1F4BB} Work",
        "\u{1F3C3}\u{200D}\u{2640}\u{FE0F} Runner",
        "\u{2764}\u{FE0F} desktop",
        "\u{1F5A5}\u{FE0F}",
        "1\u{FE0F}\u{20E3} first",
        "\u{0644}\u{067E}\u{200C}\u{062A}\u{0627}\u{067E}",
        "\u{0915}\u{094D}\u{200D}\u{0937}",
        "Fake h\u{043E}st",
        "\u{FDFD}",
        "Caf\u{E9} \u{1F680}",
        "\u{203C}\u{FE0F} prod",
        "\u{2139}\u{FE0F} info",
        "\u{3030}\u{FE0F}",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E007F} London",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0073}\u{E0063}\u{E0074}\u{E007F}",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0077}\u{E006C}\u{E0073}\u{E007F}",
        // Mongolian letters with their free variation selectors.
        "\u{1820}\u{180B}\u{1828}",
        "\u{182D}\u{180F}",
    ] {
        assert_eq!(listed_name(label), label, "{}", label.escape_unicode());
    }
}

#[test]
fn relay_review_names_an_environment_by_its_id_when_its_label_renders_blank_or_hides_text() {
    for label in [
        "\u{2800}",
        "\u{3000}\u{2800}",
        "\u{E000}\u{E001}",
        "\u{FFFC}",
        "\u{FFFD}",
        "\u{0378}",
        "\u{0336}\u{0336}",
        "Fake host\u{0336}\u{0336}\u{0336}\u{0336}\u{0336}\u{0336}\u{0336}\u{0336}",
        "\u{FE0F}",
        "\u{200D}",
        "a\u{200D}",
        "\u{200D}a",
        "\u{1F468}\u{200D}\u{200D}\u{1F4BB}",
        "Machine\u{200D}hidden",
        "Machine\u{200C}hidden",
        "caf\u{200D}\u{E9}",
        "Machine\u{FE0F}hidden",
        "\u{1F600}\u{FE0F}\u{FE0F}",
        "Machine\u{200B}hidden",
        "Machine\u{202E}exe",
        "Fake\nHTTP endpoint",
        "\u{1D159}",
        "\u{1D159}\u{1D159}\u{1D159}",
        // Tag characters hide text unless they close a flag sequence.
        "\u{1F3F4}\u{E0067}\u{E0062}",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}",
        "x\u{E0067}\u{E007F}",
        "\u{E007F}",
        "\u{1F3F4}\u{E0047}\u{E007F}",
        "\u{1F3F4}\u{E0067}x\u{E0062}\u{E007F}",
        "\u{1F3F4}\u{E0067}\u{E007F}\u{E0062}\u{E007F}",
        "\u{1F3F4}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E0061}\u{E007F}",
        // Only the three flags emoji define: "ignore", another region, a longer England.
        "\u{1F3F4}\u{E0069}\u{E0067}\u{E006E}\u{E006F}\u{E0072}\u{E0065}\u{E007F}",
        "Work \u{1F3F4}\u{E0075}\u{E0073}\u{E0063}\u{E0061}\u{E007F}",
        "\u{1F3F4}\u{E0067}\u{E0062}\u{E0065}\u{E006E}\u{E0067}\u{E0061}\u{E007F}",
        // A Mongolian variation selector hides text anywhere but after a Mongolian letter.
        "\u{180B}",
        "Machine\u{180B}hidden",
        "\u{1820}\u{180B}\u{180C}",
        "\u{1820}\u{180E}",
    ] {
        assert_eq!(listed_name(label), ENV, "{}", label.escape_unicode());
    }
}

#[test]
fn relay_review_hides_an_environment_whose_id_is_not_safe_to_show() {
    let mut harness = Harness::new(ENV);
    {
        let mut state = harness.server().state.borrow_mut();
        state.signed_in = true;
        state.relay_other_environment = true;
        state.relay_other_environment_id = Some("env\u{202E}evil".into());
    }
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let listing = client.relay_environments().unwrap();
    assert!(listing.listed);
    assert_eq!(listing.environments.len(), 1);
    assert!(client.relay_route_review(&environment(ENV)).is_some());
}

#[test]
fn an_account_switch_while_the_app_was_closed_drops_the_old_accounts_relay_route() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    drop(client);
    harness.settle();

    harness.server().state.borrow_mut().host_account = Some("other-account".into());
    harness
        .server()
        .state
        .borrow_mut()
        .environment_requests
        .clear();
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert!(restored.environments().is_empty());
    assert!(requested_hosts(&harness).is_empty());
    // The environment's own token goes with its route. The relay-access token that remains
    // belongs to the signed-in account, which refreshed the listing.
    assert_eq!(
        saved(
            &mut harness,
            StorageArea::Secure,
            "authorization.remote-dpop"
        ),
        0
    );
}

#[test]
fn restarting_under_the_same_account_keeps_the_relay_route() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    drop(client);
    harness.settle();
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
}

#[test]
fn a_failing_host_session_at_startup_does_not_block_a_direct_pairing() {
    let mut harness = Harness::new(ENV);
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    harness.settle();
    drop(client);
    harness.settle();

    harness.server().state.borrow_mut().host_session_fails = true;
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    let entry = &restored.environments()[0];
    assert_eq!(entry.state.phase, Phase::Connected, "{:?}", entry.state);
    assert_eq!(route_modes(&restored), [ConnectionMode::Remote]);
}

#[test]
fn a_relay_route_connects_once_the_host_session_that_failed_at_startup_reads_again() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    drop(client);
    harness.settle();

    harness.server().state.borrow_mut().host_session_fails = true;
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_ne!(restored.environments()[0].state.phase, Phase::Connected);

    // The read recovers without any host event: the runtime asks again.
    harness.server().state.borrow_mut().host_session_fails = false;
    harness.advance(120_000);
    let entry = &restored.environments()[0];
    assert_eq!(entry.state.phase, Phase::Connected, "{:?}", entry.state);
    assert_eq!(route_modes(&restored), [ConnectionMode::Relay]);
}

#[test]
fn a_mixed_environment_connects_over_its_direct_route_while_the_host_session_fails() {
    let mut harness = Harness::new(ENV);
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    harness.server().state.borrow_mut().signed_in = true;
    harness
        .platform
        .fake
        .emit(t3_client::platform::PlatformEvent::CredentialsChanged);
    harness.settle();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    drop(client);
    harness.settle();

    harness.server().state.borrow_mut().host_session_fails = true;
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);

    assert_eq!(
        route_modes(&restored),
        [ConnectionMode::Remote, ConnectionMode::Relay]
    );
}

#[test]
fn a_mixed_environment_is_restarted_for_its_account_once_the_host_session_reads_again() {
    let mut harness = Harness::new(ENV);
    let client = relay_runtime(&harness);
    harness.run(client.pair(pairing())).unwrap();
    harness.server().state.borrow_mut().signed_in = true;
    harness
        .platform
        .fake
        .emit(t3_client::platform::PlatformEvent::CredentialsChanged);
    harness.settle();
    add_relay_route(&mut harness, &client, ENV);
    harness.advance(5_000);
    drop(client);
    harness.settle();

    harness.server().state.borrow_mut().host_session_fails = true;
    let restored = relay_runtime(&harness);
    harness.run(restored.restore()).unwrap();
    harness.advance(5_000);
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);

    // While the read keeps failing nothing starts the environment again.
    harness.advance(30_000);
    harness
        .server()
        .state
        .borrow_mut()
        .environment_requests
        .clear();
    harness.advance(30_000);
    assert!(requested_hosts(&harness).is_empty());

    // The read recovers with no host event: the environment, captured without its account, is
    // started again and now has it.
    harness.server().state.borrow_mut().host_session_fails = false;
    harness.advance(120_000);
    assert!(
        !requested_hosts(&harness).is_empty(),
        "the environment was not restarted for its account"
    );
    assert_eq!(restored.environments()[0].state.phase, Phase::Connected);
    assert_eq!(
        route_modes(&restored),
        [ConnectionMode::Remote, ConnectionMode::Relay]
    );
}

#[test]
fn a_host_without_a_session_source_is_asked_once_not_every_retry() {
    let mut harness = Harness::new(ENV);
    let reads = std::rc::Rc::new(std::cell::Cell::new(0usize));
    let counter = reads.clone();
    *harness.platform.cloud_session.borrow_mut() = Some(std::rc::Rc::new(move |action| {
        matches!(action, t3_client::platform::HostAction::CloudIdentity).then(|| {
            counter.set(counter.get() + 1);
            futures::FutureExt::boxed_local(async {
                Err(t3_client::platform::PlatformError::Unsupported(
                    "no session source".into(),
                ))
            })
        })
    }));
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    harness.advance(600_000);
    assert_eq!(reads.get(), 1, "an unsupported read was retried");

    // A host event still makes it ask again.
    harness
        .platform
        .fake
        .emit(t3_client::platform::PlatformEvent::CredentialsChanged);
    harness.settle();
    assert_eq!(reads.get(), 2);
    harness.advance(600_000);
    assert_eq!(reads.get(), 2);
}

#[test]
fn relay_review_offers_the_endpoint_that_connect_returned_instead_of_the_listed_one() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    // The relay still lists the reviewed endpoint but `/connect` answers with another one.
    harness.server().state.borrow_mut().relay_connect_endpoint = Some(moved_relay_endpoint(
        "https://moved.test",
        "wss://moved.test",
    ));
    harness
        .run(client.add_reviewed_relay_environment(review.clone()))
        .unwrap();
    harness.advance(5_000);
    let entry = &client.environments()[0];
    assert_ne!(entry.state.phase, Phase::Connected);
    let failure = entry.state.last_failure.clone().unwrap();
    assert!(
        failure
            .detail
            .contains("different from the one you reviewed"),
        "{}",
        failure.detail
    );
    assert!(
        requested_hosts(&harness)
            .iter()
            .all(|host| host != "moved.test")
    );

    // Settings has something to review: the origins `/connect` returned, not the listed ones.
    let offered = client.relay_route_review(&environment(ENV)).unwrap();
    assert_eq!(offered.http_origin(), "https://moved.test");
    assert_eq!(offered.socket_origin(), "wss://moved.test");
    assert!(!offered.matches_saved_route(&entry.routes[0]));

    harness
        .run(client.add_reviewed_relay_environment(offered))
        .unwrap();
    harness.advance(5_000);
    assert_eq!(client.environments()[0].state.phase, Phase::Connected);
    assert!(
        requested_hosts(&harness)
            .iter()
            .any(|host| host == "moved.test")
    );
}

#[test]
fn relay_review_does_not_offer_a_returned_endpoint_the_client_would_never_use() {
    let mut harness = Harness::new(ENV);
    harness.server().state.borrow_mut().signed_in = true;
    let client = relay_runtime(&harness);
    harness.run(client.restore()).unwrap();
    let review = client.relay_route_review(&environment(ENV)).unwrap();
    harness.server().state.borrow_mut().relay_connect_endpoint = Some(moved_relay_endpoint(
        "http://insecure.test",
        "ws://insecure.test",
    ));
    harness
        .run(client.add_reviewed_relay_environment(review.clone()))
        .unwrap();
    harness.advance(5_000);
    assert_ne!(client.environments()[0].state.phase, Phase::Connected);
    assert_eq!(
        client
            .relay_route_review(&environment(ENV))
            .unwrap()
            .http_origin(),
        review.http_origin()
    );
}
