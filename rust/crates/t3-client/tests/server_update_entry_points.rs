//! The update entry points "Update everything" and the connect screen use: a remote desktop
//! app's update (S11) and a saved server too old for this client, updated through a bare socket
//! before it connects (O06).
#![cfg(feature = "testing")]
use futures::{FutureExt, executor::LocalPool, task::LocalSpawnExt};
use serde_json::json;
use std::rc::Rc;
use t3_client::{
    ClientError, ClientStore,
    composition::{ClientRuntime, Spawner, outdated_update::OutdatedServer},
    services::updates::ServerUpdateState,
    testing::{CallKind, environment::FakeEnvironment},
    types::EnvironmentId,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

struct Harness {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<t3_client::testing::environment::EnvironmentPlatform>,
}

fn id() -> EnvironmentId {
    EnvironmentId("env".into())
}

fn outdated(from: &str) -> Harness {
    let mut pool = LocalPool::new();
    let handle = pool.spawner();
    let spawner: Spawner = Rc::new(move |task| {
        let _ = handle.spawn_local(task);
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    server.edit_descriptor(|descriptor| {
        descriptor["orchestrationProtocolVersion"] = json!(1);
        descriptor["serverVersion"] = json!(from);
        descriptor["capabilities"]["serverSelfUpdate"] = json!("boot-service");
    });
    server.register("server.updateServer", CallKind::Unary);
    let runtime = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    let pair = runtime.pair(server.pairing());
    pool.run_until(pair).expect("saved for an update");
    pool.run_until_stalled();
    Harness {
        pool,
        server,
        runtime,
    }
}

#[test]
fn removing_an_outdated_server_cancels_its_update_and_allows_repair() {
    let mut h = outdated("1.0.0");
    let _held_reply = h.server.defer_reply("server.updateServer");
    let in_flight = h
        .runtime
        .update_outdated_server(&id(), "1.1.0".into(), Some("1.0.0".into()));
    h.pool.run_until_stalled();
    assert_eq!(h.server.calls("server.updateServer").len(), 1);

    h.pool.run_until(h.runtime.remove(&id())).expect("removed");
    h.pool
        .run_until(h.runtime.pair(h.server.pairing()))
        .expect("re-paired");
    h.pool.run_until_stalled();
    assert!(h.runtime.server_update_required(&id()));

    h.server.reply(
        "server.updateServer",
        Ok(json!({"targetVersion":"1.1.0","method":"boot-service"})),
    );
    let mut after_repair =
        h.runtime
            .update_outdated_server(&id(), "1.1.0".into(), Some("1.0.0".into()));
    h.pool.run_until_stalled();
    assert_eq!(
        h.server.calls("server.updateServer").len(),
        2,
        "stale reservation from removed environment must not block re-paired environment"
    );
    assert!(matches!(
        settled(&mut h.pool, in_flight),
        Err(ClientError::Cancelled)
    ));
    h.server.reset_descriptor();
    h.server
        .edit_descriptor(|descriptor| descriptor["serverVersion"] = json!("1.1.0"));
    h.server
        .edit_config(|config| config["environment"]["serverVersion"] = json!("1.1.0"));
    h.server.host_platform().advance(2_000);
    assert_eq!(
        settled(&mut h.pool, &mut after_repair).expect("after repair updated"),
        "1.1.0"
    );
}

/// Runs `future` until nothing more can happen without the clock or the server; a refusal must
/// settle by then, so a missing guard fails here instead of waiting for a reply forever.
fn settled<T>(pool: &mut LocalPool, future: impl Future<Output = T> + Unpin) -> T {
    let mut future = future;
    for _ in 0..64 {
        if let Some(output) = (&mut future).now_or_never() {
            return output;
        }
        pool.run_until_stalled();
    }
    panic!("the update was still waiting when it should have been refused");
}

#[test]
fn an_outdated_server_updates_over_a_bare_socket_and_connects() {
    let mut h = outdated("1.0.0");
    assert!(h.runtime.server_update_required(&id()));
    let description = h
        .pool
        .run_until(h.runtime.describe_outdated_server(&id(), "1.1.0".into()));
    assert_eq!(
        description.expect("described"),
        OutdatedServer::Updatable {
            from: "1.0.0".into()
        }
    );
    h.server.reply(
        "server.updateServer",
        Ok(json!({"targetVersion":"1.1.0","method":"boot-service"})),
    );
    let mut update = h
        .runtime
        .update_outdated_server(&id(), "1.1.0".into(), Some("1.0.0".into()));
    // A second control can press Update before the owned task first publishes Running.
    let duplicate = h
        .runtime
        .clone()
        .update_outdated_server(&id(), "1.1.0".into(), None);
    assert!(matches!(
        settled(&mut h.pool, duplicate),
        Err(ClientError::Cancelled)
    ));
    let other = h.runtime.update_outdated_server(
        &EnvironmentId("another-environment".into()),
        "1.1.0".into(),
        None,
    );
    assert!(matches!(
        settled(&mut h.pool, other),
        Err(ClientError::Unsupported(_))
    ));
    h.pool.run_until_stalled();
    let state = h.runtime.server_updates().state(id()).snapshot().value;
    assert!(
        matches!(state.as_deref(), Some(ServerUpdateState::Running { .. })),
        "{state:?} calls {:?}",
        h.server.calls("server.updateServer")
    );
    assert_eq!(
        h.server.calls("server.updateServer"),
        [json!({"targetVersion":"1.1.0"})]
    );
    h.server.reset_descriptor();
    h.server
        .edit_descriptor(|descriptor| descriptor["serverVersion"] = json!("1.1.0"));
    h.server
        .edit_config(|config| config["environment"]["serverVersion"] = json!("1.1.0"));
    h.server.host_platform().advance(2_000);
    let version = h.pool.run_until(&mut update);
    assert_eq!(version.expect("updated"), "1.1.0");
    h.pool.run_until_stalled();
    assert!(!h.runtime.server_update_required(&id()));
}

#[test]
fn only_an_outdated_server_and_its_own_track_are_updated() {
    let mut h = outdated("1.0.0-nightly.20261101.1");
    // The connect screen learns of the other track before it offers an update.
    let described = settled(
        &mut h.pool,
        h.runtime.describe_outdated_server(&id(), "1.1.0".into()),
    );
    assert_eq!(
        described.expect("described"),
        OutdatedServer::CrossesTrack {
            from: "1.0.0-nightly.20261101.1".into()
        }
    );
    let result = settled(
        &mut h.pool,
        h.runtime.update_outdated_server(
            &id(),
            "1.1.0".into(),
            Some("1.0.0-nightly.20261101.1".into()),
        ),
    );
    assert!(
        matches!(&result, Err(ClientError::Rejected { message, .. }) if message.contains("Switch tracks")),
        "{result:?}"
    );
    assert!(h.server.calls("server.updateServer").is_empty());
    // A caller that has not read the host's version yet is refused all the same: the host's
    // own descriptor decides.
    let unread = settled(
        &mut h.pool,
        h.runtime
            .update_outdated_server(&id(), "1.1.0".into(), None),
    );
    assert!(
        matches!(&unread, Err(ClientError::Rejected { message, .. }) if message.contains("Switch tracks")),
        "{unread:?}"
    );
    assert!(h.server.calls("server.updateServer").is_empty());

    let mut current = outdated("1.0.0");
    current.server.reset_descriptor();
    let reconnect = current.runtime.reconnect(&id());
    let _ = current.pool.run_until(reconnect);
    current.pool.run_until_stalled();
    let refused = settled(
        &mut current.pool,
        current
            .runtime
            .update_outdated_server(&id(), "1.1.0".into(), None),
    );
    assert!(
        matches!(refused, Err(ClientError::Unsupported(_))),
        "{refused:?}"
    );
    assert!(current.server.calls("server.updateServer").is_empty());
}

fn desktop_host(scopes: &[&str], edit: impl FnOnce(&mut serde_json::Value)) -> Harness {
    let mut pool = LocalPool::new();
    let handle = pool.spawner();
    let spawner: Spawner = Rc::new(move |task| {
        let _ = handle.spawn_local(task);
    });
    let server = FakeEnvironment::new("env", spawner.clone());
    server.set_permissions(scopes);
    server.edit_config(|config| {
        config["environment"]["serverVersion"] = json!("1.0.0");
        config["environment"]["capabilities"]["serverSelfUpdate"] = json!("desktop-managed");
        config["environment"]["capabilities"]["desktopAppUpdate"] = json!(true);
        edit(config);
    });
    let runtime = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    let pair = runtime.pair(server.pairing());
    pool.run_until(pair).expect("paired");
    pool.run_until_stalled();
    Harness {
        pool,
        server,
        runtime,
    }
}

const MAINTAIN: &[&str] = &["orchestration:read", "environment:maintain"];

#[test]
fn a_remote_desktop_app_update_needs_scope_capability_and_policy() {
    let allowed = desktop_host(MAINTAIN, |_| {});
    assert!(
        allowed
            .runtime
            .prepare_desktop_app_update(&id(), "1.1.0".into())
            .is_ok()
    );
    // The managed-server path still refuses a desktop app.
    assert!(
        allowed
            .runtime
            .prepare_server_update(&id(), "1.1.0".into())
            .is_err()
    );
    let refusals = [
        desktop_host(&["orchestration:read"], |_| {}),
        desktop_host(MAINTAIN, |config| {
            config["environment"]["capabilities"]["desktopAppUpdate"] = json!(false);
        }),
        desktop_host(MAINTAIN, |config| {
            config["environment"]["capabilities"]["serverSelfUpdate"] = json!("boot-service");
        }),
        desktop_host(MAINTAIN, |config| {
            config["managedPolicy"] = json!({"organization":"Acme","lockedSettings":[],"limits":{"updates":{"mode":"off"}}});
        }),
    ];
    for (index, host) in refusals.iter().enumerate() {
        assert!(
            host.runtime
                .prepare_desktop_app_update(&id(), "1.1.0".into())
                .is_err(),
            "refusal {index} allowed"
        );
    }
    // A desktop app picks its own track: a nightly-only refusal does not apply to it.
    let stable_only = desktop_host(MAINTAIN, |config| {
        config["managedPolicy"] = json!({"organization":"Acme","lockedSettings":[],"limits":{"updates":{"mode":"auto","allowNightly":false}}});
    });
    assert!(
        stable_only
            .runtime
            .prepare_desktop_app_update(&id(), "1.1.0-nightly.20261201.1".into())
            .is_ok()
    );
}

/// A policy the organization sets after the confirmation dialog was reviewed still stops the
/// update: the start checks it again. The session refuses "updates off" on its own; only the
/// start's check knows a stable-only policy refuses a nightly target.
#[test]
fn a_policy_set_after_review_stops_the_update() {
    let off =
        json!({"organization":"Acme","lockedSettings":[],"limits":{"updates":{"mode":"off"}}});
    let stable_only = json!({"organization":"Acme","lockedSettings":[],"limits":{"updates":{"mode":"auto","allowNightly":false}}});
    let nightly = "1.1.0-nightly.20261201.1";
    for (desktop_app, from, target, policy, refusal) in [
        (
            true,
            "1.0.0",
            "1.1.0",
            &off,
            "Acme manages T3 Code updates.",
        ),
        (
            false,
            "1.0.0",
            "1.1.0",
            &off,
            "Acme manages T3 Code updates.",
        ),
        (
            false,
            "1.0.0-nightly.20261101.1",
            nightly,
            &stable_only,
            "Acme manages T3 Code updates. Only stable releases can be installed.",
        ),
    ] {
        let mut h = desktop_host(MAINTAIN, |config| {
            config["environment"]["serverVersion"] = json!(from);
            if !desktop_app {
                config["environment"]["capabilities"]["serverSelfUpdate"] = json!("boot-service");
            }
        });
        let prepared = if desktop_app {
            h.runtime.prepare_desktop_app_update(&id(), target.into())
        } else {
            h.runtime.prepare_server_update(&id(), target.into())
        }
        .expect("allowed when reviewed");
        let snapshot = h.runtime.store().snapshot();
        let environment = &snapshot.environments[&id()];
        let mut config =
            serde_json::to_value(environment.config.as_deref().expect("config")).expect("config");
        config["managedPolicy"] = policy.clone();
        assert!(h.runtime.store().set_config(
            &id(),
            environment.session,
            serde_json::from_value(config).expect("config"),
        ));
        let result = settled(&mut h.pool, h.runtime.start_server_update(prepared));
        assert!(
            matches!(&result, Err(ClientError::Rejected { message, .. }) if message == refusal),
            "{target} (desktop app {desktop_app}): {result:?}"
        );
        for method in [
            "server.updateServer",
            "server.updateServerWithProgress",
            "server.commitDesktopUpdate",
        ] {
            assert!(
                h.server.calls(method).is_empty(),
                "{target} (desktop app {desktop_app}): {method} sent"
            );
        }
    }
}
