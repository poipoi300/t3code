use super::*;
use crate::{
    ClientStore,
    composition::Spawner,
    testing::{
        CallKind,
        environment::{EnvironmentPlatform, FakeEnvironment, NOW},
    },
    types::{EnvironmentId, ThreadId},
};
use futures::{
    Future, FutureExt,
    executor::LocalPool,
    task::{LocalSpawnExt, noop_waker_ref},
};
use serde_json::{Value, json};
use std::{
    pin::pin,
    rc::Rc,
    task::{Context, Poll},
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

const STATE: &str = "subscribeDeviceState";
const LIST: &str = "device.list";
const OPEN: &str = "device.open";
const CLOSE: &str = "device.close";
const SHUTDOWN: &str = "device.shutdown";
const CONFIGURE: &str = "device.configure";
const DETAIL: &str = "device.detail";
const ACTION: &str = "device.action";
const GRANTS: &[&str] = &[
    "orchestration:read",
    "orchestration:operate",
    "settings:write",
];

struct Fixture {
    pool: LocalPool,
    server: FakeEnvironment,
    runtime: ClientRuntime<EnvironmentPlatform>,
    key: ThreadKey,
}

impl Fixture {
    fn new(scopes: &[&str], serves_device: bool) -> Self {
        let mut pool = LocalPool::new();
        let spawner = pool.spawner();
        let spawn: Spawner =
            Rc::new(move |task| spawner.spawn_local(task).expect("spawn fixture task"));
        let server = FakeEnvironment::new("host", spawn.clone());
        server.set_permissions(scopes);
        if serves_device {
            server.register(STATE, CallKind::Stream);
            for method in [LIST, OPEN, CLOSE, SHUTDOWN, CONFIGURE, DETAIL, ACTION] {
                server.register(method, CallKind::Unary);
            }
        }
        let runtime = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawn,
        );
        pool.run_until(runtime.pair(server.pairing()))
            .expect("pair fake host");
        pool.run_until_stalled();
        Self {
            pool,
            server,
            runtime,
            key: key("host", "thread"),
        }
    }

    fn panel(&self) -> DevicePreview<EnvironmentPlatform> {
        self.runtime.device_preview(self.key.clone())
    }

    fn assert_no_commands(&self) {
        for method in [LIST, OPEN, CLOSE, SHUTDOWN, CONFIGURE, DETAIL, ACTION] {
            assert!(
                self.server.calls(method).is_empty(),
                "{method} reached the host"
            );
        }
    }
}

fn key(environment: &str, thread: &str) -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId(environment.into()),
        thread: ThreadId(thread.into()),
    }
}

fn device_value() -> Value {
    json!({"hostId":"local","id":"pixel","platform":"android","name":"Pixel","version":"35","booted":true,"physical":false})
}

fn device() -> DeviceSummary {
    serde_json::from_value(device_value()).expect("fixture device")
}

fn session_value(thread: &str) -> Value {
    json!({"threadId":thread,"hostId":"local","deviceId":"pixel","platform":"android","openedAt":NOW})
}

fn session(thread: &str) -> DeviceSession {
    serde_json::from_value(session_value(thread)).expect("fixture session")
}

fn configure() -> DeviceConfigureInput {
    DeviceConfigureInput {
        enabled: Some(Some(true)),
        agent_access_enabled: None,
        onboarding_completed: None,
    }
}

fn state_value() -> Value {
    let mut own = device_value();
    own["threadId"] = json!("thread");
    let mut other = device_value();
    other["threadId"] = json!("other");
    json!({
        "hostStatus":"ready","hostStatuses":{},"devices":[device_value()],
        "sessions":[session_value("other"), session_value("thread")],
        "bootingDevices":[other,own],"onboardingCompleted":true,"agentAccessEnabled":false,
        "hubBasePath":"/api/device-hub","revision":1,"hosts":[]
    })
}

#[test]
fn commands_refuse_a_changed_thread_or_environment() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    for selected in [
        None,
        Some(key("host", "other")),
        Some(key("other", "thread")),
    ] {
        for error in fixture.pool.run_until(async {
            let selected = selected.as_ref();
            [
                panel.list(&access, selected).await.expect_err("stale list"),
                panel
                    .configure(&access, selected, configure())
                    .await
                    .expect_err("stale configuration"),
                panel
                    .open(&access, selected, device())
                    .await
                    .expect_err("stale open"),
                panel
                    .close(&access, selected, session("thread"))
                    .await
                    .expect_err("stale close"),
                panel
                    .shutdown(&access, selected, device())
                    .await
                    .expect_err("stale shutdown"),
            ]
        }) {
            assert!(matches!(error, ClientError::SessionChanged), "{error:?}");
        }
    }
    fixture.assert_no_commands();
}

#[test]
fn commands_refuse_a_replaced_session_even_for_the_same_thread() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let old = panel.access().expect("first session");
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    assert_ne!(panel.access().expect("replacement session"), old);
    assert!(
        !panel.is_current(&old),
        "the old frame is stale even though the thread still matches"
    );
    let result = fixture
        .pool
        .run_until(panel.open(&old, Some(&fixture.key), device()));
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn stream_filters_foreign_thread_entries_and_refuses_a_foreign_binding() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    for foreign in [key("host", "other"), key("other", "thread")] {
        let mut wrong = fixture.runtime.device_preview(foreign).state(&access);
        let result = fixture.pool.run_until(wrong.next());
        assert!(
            matches!(result, Some(Err(ClientError::SessionChanged))),
            "{result:?}"
        );
    }
    assert!(fixture.server.calls(STATE).is_empty());
    fixture.server.stream_snapshot(STATE, vec![state_value()]);
    let mut stream = panel.state(&access);
    let frame = fixture
        .pool
        .run_until(stream.next())
        .expect("device snapshot")
        .expect("supported");
    assert_eq!(frame.sessions, [session("thread")]);
    let booting = frame.booting_devices.flatten().expect("booting devices");
    assert_eq!(
        booting
            .iter()
            .map(|device| &device.thread_id)
            .collect::<Vec<_>>(),
        [&fixture.key.thread]
    );
}

#[test]
fn buffered_state_from_a_replaced_generation_is_discarded() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let updates = fixture.server.stream_updates(STATE);
    let mut stream = panel.state(&access);
    assert!(stream.next().now_or_never().is_none());
    fixture.pool.run_until_stalled();
    updates
        .unbounded_send(state_value())
        .expect("old server frame");
    fixture.pool.run_until_stalled();
    // Invalidate the store lease while the socket still has a buffered frame.
    fixture
        .runtime
        .store()
        .begin_session(fixture.key.environment.clone());
    let frame = fixture.pool.run_until(stream.next());
    assert!(
        matches!(frame, Some(Err(ClientError::SessionChanged))),
        "{frame:?}"
    );
}

#[test]
fn setup_and_device_operation_grants_are_independent() {
    for (scope, operate, writable) in [
        ("orchestration:operate", true, false),
        ("settings:write", false, true),
    ] {
        let mut fixture = Fixture::new(&["orchestration:read", scope], true);
        let panel = fixture.panel();
        let access = panel.access().expect("read access");
        assert_eq!(
            (access.can_operate, access.can_configure),
            (operate, writable)
        );
        let selected = Some(&fixture.key);
        if !operate {
            let result = fixture
                .pool
                .run_until(panel.open(&access, selected, device()));
            assert!(
                matches!(result, Err(ClientError::PermissionDenied { .. })),
                "{result:?}"
            );
        }
        if !writable {
            let result = fixture
                .pool
                .run_until(panel.configure(&access, selected, configure()));
            assert!(
                matches!(result, Err(ClientError::PermissionDenied { .. })),
                "{result:?}"
            );
        }
        fixture.assert_no_commands();
    }
    let fixture = Fixture::new(&["settings:write"], true);
    assert!(matches!(
        fixture.panel().access(),
        Err(ClientError::PermissionDenied { .. })
    ));
    assert!(fixture.server.calls(STATE).is_empty());
}

#[test]
fn closing_a_foreign_thread_session_sends_nothing() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let error = fixture
        .pool
        .run_until(panel.close(&access, Some(&fixture.key), session("other")));
    assert!(
        matches!(error, Err(ClientError::SessionChanged)),
        "{error:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn an_open_reply_for_another_thread_is_not_a_usable_target() {
    let mut fixture = Fixture::new(GRANTS, true);
    fixture.server.reply(OPEN, Ok(session_value("other")));
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let answer = fixture
        .pool
        .run_until(panel.open(&access, Some(&fixture.key), device()));
    assert!(
        matches!(answer, Err(ClientError::DeliveryUnknown)),
        "{answer:?}"
    );
    assert_eq!(fixture.server.calls(OPEN).len(), 1);
}

#[test]
fn an_unsent_command_reports_selection_changed() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let mut call = pin!(panel.open(&access, Some(&fixture.key), device()));
    assert!(matches!(
        call.as_mut()
            .poll(&mut Context::from_waker(noop_waker_ref())),
        Poll::Pending
    ));
    fixture
        .runtime
        .client(&fixture.key.environment)
        .expect("connection")
        .session()
        .expect("endpoint")
        .invalidate();
    let answer = fixture.pool.run_until(call);
    assert!(
        matches!(answer, Err(ClientError::SessionChanged)),
        "{answer:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn loss_after_sending_never_retries_an_open_close_or_shutdown() {
    for method in [OPEN, CLOSE, SHUTDOWN] {
        let mut fixture = Fixture::new(GRANTS, true);
        let _held = fixture.server.defer_reply(method);
        let panel = fixture.panel();
        let access = panel.access().expect("device access");
        let selected = Some(&fixture.key);
        let mut call = match method {
            OPEN => panel
                .open(&access, selected, device())
                .map(|answer| answer.map(drop))
                .boxed_local(),
            CLOSE => panel
                .close(&access, selected, session("thread"))
                .boxed_local(),
            SHUTDOWN => panel.shutdown(&access, selected, device()).boxed_local(),
            _ => unreachable!(),
        };
        assert!(matches!(
            call.as_mut()
                .poll(&mut Context::from_waker(noop_waker_ref())),
            Poll::Pending
        ));
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(method).len(), 1);
        fixture.server.disconnect_sockets();
        let answer = fixture.pool.run_until(call);
        assert!(
            matches!(answer, Err(ClientError::DeliveryUnknown)),
            "{method}: {answer:?}"
        );
        fixture
            .pool
            .run_until(fixture.runtime.reconnect(&fixture.key.environment))
            .expect("reconnect after loss");
        fixture.pool.run_until_stalled();
        assert_eq!(fixture.server.calls(method).len(), 1);
    }
}

#[test]
fn a_host_without_the_stream_is_unsupported() {
    let mut fixture = Fixture::new(GRANTS, false);
    let panel = fixture.panel();
    let mut stream = panel.state(&panel.access().expect("connected session"));
    let result = fixture
        .pool
        .run_until(stream.next())
        .expect("reported failure");
    assert!(
        matches!(result, Err(ClientError::Unsupported(_))),
        "{result:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn active_bindings_recheck_revoked_grants_without_a_reconnect() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("all original grants");
    let endpoint = fixture
        .runtime
        .client(&fixture.key.environment)
        .expect("client")
        .session()
        .expect("session");
    endpoint.update_grants(crate::permissions::SessionGrants {
        scopes: ["orchestration:read".into()].into(),
        valid: true,
    });
    let selected = Some(&fixture.key);
    let (open, close, shutdown, configure) = fixture.pool.run_until(async {
        (
            panel.open(&access, selected, device()).await.map(drop),
            panel.close(&access, selected, session("thread")).await,
            panel.shutdown(&access, selected, device()).await,
            panel.configure(&access, selected, self::configure()).await,
        )
    });
    for result in [open, close, shutdown, configure] {
        assert!(
            matches!(result, Err(ClientError::PermissionDenied { .. })),
            "{result:?}"
        );
    }
    fixture.assert_no_commands();
}

#[test]
fn a_stream_stops_exposing_frames_when_read_access_is_revoked() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("original grants");
    let updates = fixture.server.stream_updates(STATE);
    let mut stream = panel.state(&access);
    assert!(stream.next().now_or_never().is_none());
    fixture.pool.run_until_stalled();
    let endpoint = fixture
        .runtime
        .client(&fixture.key.environment)
        .expect("client")
        .session()
        .expect("session");
    endpoint.update_grants(crate::permissions::SessionGrants {
        scopes: ["orchestration:operate".into()].into(),
        valid: true,
    });
    updates.unbounded_send(state_value()).expect("queued frame");
    let next = fixture.pool.run_until(stream.next());
    assert!(
        matches!(next, Some(Err(ClientError::PermissionDenied { .. }))),
        "{next:?}"
    );

    let mut new = panel.state(&access);
    let next = fixture.pool.run_until(new.next());
    assert!(
        matches!(next, Some(Err(ClientError::PermissionDenied { .. }))),
        "{next:?}"
    );
    assert_eq!(fixture.server.calls(STATE).len(), 1);
    let result = fixture
        .pool
        .run_until(panel.open(&access, Some(&fixture.key), device()));
    assert!(
        matches!(result, Err(ClientError::PermissionDenied { .. })),
        "{result:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn host_retry_requires_advertised_support_a_failed_host_and_operate_access() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let host = DeviceHostId::from("local");
    let mut state = state_value();
    state["hostStatuses"]["local"] = json!({"status":"failed"});
    let selected = Some(&fixture.key);

    for (capability, hub, host_status) in [
        (Value::Null, "ready", "failed"),
        (json!(true), "disabled", "failed"),
        (json!(true), "ready", "starting"),
    ] {
        let mut snapshot = state.clone();
        snapshot["supportsHostRetry"] = capability;
        snapshot["hostStatus"] = json!(hub);
        snapshot["hostStatuses"]["local"]["status"] = json!(host_status);
        let snapshot = serde_json::from_value(snapshot).expect("device state");
        let result =
            fixture
                .pool
                .run_until(panel.retry_host(&access, selected, &snapshot, host.clone()));
        assert!(
            matches!(result, Err(ClientError::SessionChanged)),
            "{result:?}"
        );
    }
    fixture.assert_no_commands();

    state["supportsHostRetry"] = json!(true);
    fixture.server.reply(LIST, Ok(state.clone()));
    let state = serde_json::from_value(state).expect("retryable state");
    fixture
        .pool
        .run_until(panel.retry_host(&access, selected, &state, host.clone()))
        .expect("retry failed host");
    assert_eq!(fixture.server.calls(LIST), [json!({"retryHostId":"local"})]);

    let mut read_only = Fixture::new(&["orchestration:read"], true);
    let panel = read_only.panel();
    let access = panel.access().expect("read access");
    let result =
        read_only
            .pool
            .run_until(panel.retry_host(&access, Some(&read_only.key), &state, host));
    assert!(
        matches!(result, Err(ClientError::PermissionDenied { .. })),
        "{result:?}"
    );
    read_only.assert_no_commands();
}

#[test]
fn device_rejections_surface_typescript_messages_from_the_wire() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let node_reason = "Local device support requires Node.js. Install Node.js and make sure node is on PATH, then retry.";
    let cases = [
        (
            json!({"_tag":"DeviceHostUnavailableError","hostId":"local","hostLabel":"This machine",
                "reason":node_reason,"cause":{"name":"NodeRuntimeUnavailableError","message":node_reason}}),
            format!("This machine is unavailable: {node_reason}"),
        ),
        (
            json!({"_tag":"DeviceHostUnavailableError","hostId":"remote","reason":"Offline"}),
            "Device host remote is unavailable: Offline".into(),
        ),
        (
            json!({"_tag":"DevicePlatformUnavailableError","hostId":"mac","platform":"ios","reason":"Xcode is missing"}),
            "ios devices are unavailable on host mac: Xcode is missing".into(),
        ),
        (
            json!({"_tag":"DeviceNotFoundError","hostId":"local","deviceId":"pixel"}),
            "Device pixel was not found on host local.".into(),
        ),
        (
            json!({"_tag":"DeviceBootError","hostId":"local","deviceId":"pixel","reason":"disk_space",
                "diagnostics":"Required 8 GB\nAvailable 2 GB","cause":{"message":"simctl refused boot"}}),
            "Device pixel failed to boot: There is not enough free disk space on its device host.\n\nRequired 8 GB\nAvailable 2 GB".into(),
        ),
        (
            json!({"_tag":"DeviceBootError","hostId":"local","deviceId":"pixel","reason":"timeout","cause":null}),
            "Device pixel failed to boot: The device did not become ready in time. The device host sent no details. Try again or open another device; if it keeps failing, check the device on that host.".into(),
        ),
        (
            json!({"_tag":"DeviceBootError","hostId":"local","deviceId":"pixel","reason":"launch_failed","diagnostics":"","cause":null}),
            "Device pixel failed to boot: The simulator or emulator could not start. The device host sent no details. Try again or open another device; if it keeps failing, check the device on that host.".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"shutdown","reason":"command_failed","exitCode":7,"cause":null}),
            "Device shutdown failed: The device command failed (exit code 7).".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"shutdown","reason":"command_failed","cause":null}),
            "Device shutdown failed: The device command failed.".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"list","reason":"request_failed","cause":null}),
            "Device list failed: Could not communicate with device support. Try refreshing devices.".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"open","reason":"invalid_payload","cause":null}),
            "Device open failed: The device request could not be encoded.".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"configure","reason":"settings_failed","cause":null}),
            "Device configure failed: Could not read or save device settings.".into(),
        ),
        (
            json!({"_tag":"DeviceOperationError","operation":"close","reason":"hub_rejected","cause":null}),
            "Device close failed: The device hub could not complete the request.".into(),
        ),
        (
            json!({"_tag":"DeviceActionUnavailableError","operation":"shutdown","platform":"android","reason":"helper_missing"}),
            "Device shutdown requires a helper missing from this install. Set up device support again.".into(),
        ),
        (
            json!({"_tag":"DeviceActionUnavailableError","operation":"shutdown","platform":"android","reason":"unsupported"}),
            "Device shutdown is not supported on android.".into(),
        ),
        (
            json!({"_tag":"EnvironmentAuthorizationError","message":"The host denied device access","requiredScope":"orchestration:operate"}),
            "The host denied device access".into(),
        ),
    ];
    for (wire, expected) in cases {
        fixture.server.reply(OPEN, Err(wire.clone()));
        let error = fixture
            .pool
            .run_until(panel.open(&access, Some(&fixture.key), device()))
            .expect_err("wire rejection");
        assert!(
            matches!(error, ClientError::Rejected { .. }),
            "{wire}: {error:?}"
        );
        assert_eq!(error.to_string(), expected, "{wire}");
    }
}

fn detail_value() -> Value {
    json!({"hostId":"local","deviceId":"pixel","settings":{"appearance":"dark"},"foregroundApp":null,"readAt":NOW})
}

fn dark_mode() -> DeviceActionInput {
    serde_json::from_value(json!({
        "hostId":"local","deviceId":"pixel","type":"setAppearance","value":"dark"
    }))
    .expect("action")
}

#[test]
fn detail_and_actions_refuse_a_changed_selection_before_anything_is_sent() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    for selected in [
        None,
        Some(key("host", "other")),
        Some(key("other", "thread")),
    ] {
        let selected = selected.as_ref();
        let detail = fixture
            .pool
            .run_until(panel.detail(&access, selected, &device()));
        let action = fixture
            .pool
            .run_until(panel.action(&access, selected, dark_mode()));
        assert!(
            matches!(detail, Err(ClientError::SessionChanged)),
            "{detail:?}"
        );
        assert!(
            matches!(action, Err(ClientError::SessionChanged)),
            "{action:?}"
        );
    }
    let old = panel.access().expect("first session");
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    let action = fixture
        .pool
        .run_until(panel.action(&old, Some(&fixture.key), dark_mode()));
    assert!(
        matches!(action, Err(ClientError::SessionChanged)),
        "{action:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn a_read_only_connection_reads_a_device_but_cannot_act_on_it() {
    let mut fixture = Fixture::new(&["orchestration:read"], true);
    fixture.server.reply(DETAIL, Ok(detail_value()));
    let panel = fixture.panel();
    let access = panel.access().expect("read access");
    let selected = Some(&fixture.key);
    let detail = fixture
        .pool
        .run_until(panel.detail(&access, selected, &device()))
        .expect("detail");
    assert_eq!(detail.device_id.0, "pixel");
    let action = fixture
        .pool
        .run_until(panel.action(&access, selected, dark_mode()));
    assert!(
        matches!(action, Err(ClientError::PermissionDenied { .. })),
        "{action:?}"
    );
    assert!(fixture.server.calls(ACTION).is_empty());
}

#[test]
fn an_operator_acts_on_the_device_the_action_names() {
    let mut fixture = Fixture::new(GRANTS, true);
    fixture.server.reply(ACTION, Ok(detail_value()));
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let detail = fixture
        .pool
        .run_until(panel.action(&access, Some(&fixture.key), dark_mode()))
        .expect("action");
    assert_eq!(detail.device_id.0, "pixel");
    let calls = fixture.server.calls(ACTION);
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], json!("setAppearance"));
}

#[test]
fn loss_after_sending_an_action_is_unknown_and_never_replayed() {
    let mut fixture = Fixture::new(GRANTS, true);
    let _held = fixture.server.defer_reply(ACTION);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let mut call = panel
        .action(&access, Some(&fixture.key), dark_mode())
        .boxed_local();
    assert!(matches!(
        call.as_mut()
            .poll(&mut Context::from_waker(noop_waker_ref())),
        Poll::Pending
    ));
    fixture.pool.run_until_stalled();
    assert_eq!(fixture.server.calls(ACTION).len(), 1);
    fixture.server.disconnect_sockets();
    let answer = fixture.pool.run_until(call);
    assert!(
        matches!(answer, Err(ClientError::DeliveryUnknown)),
        "{answer:?}"
    );
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect after loss");
    fixture.pool.run_until_stalled();
    assert_eq!(fixture.server.calls(ACTION).len(), 1);
}

#[test]
fn an_unsent_action_reports_selection_changed() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let mut call = pin!(panel.action(&access, Some(&fixture.key), dark_mode()));
    assert!(matches!(
        call.as_mut()
            .poll(&mut Context::from_waker(noop_waker_ref())),
        Poll::Pending
    ));
    fixture
        .runtime
        .client(&fixture.key.environment)
        .expect("connection")
        .session()
        .expect("endpoint")
        .invalidate();
    let answer = fixture.pool.run_until(call);
    assert!(
        matches!(answer, Err(ClientError::SessionChanged)),
        "{answer:?}"
    );
    fixture.assert_no_commands();
}

#[test]
fn hub_access_names_the_host_and_belongs_to_the_session_that_asked() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let host: DeviceHostId = serde_json::from_value(json!("ssh-mac")).expect("host id");
    let hub = fixture
        .pool
        .run_until(panel.hub_access(&access, Some(&fixture.key), &host))
        .expect("hub access");
    let hub = hub.into_inner();
    assert!(
        hub.http_base.ends_with("/api/device-hub"),
        "{}",
        hub.http_base
    );
    assert!(hub.ws_base.starts_with("ws"));
    assert_eq!(hub.query.get("hostId").map(String::as_str), Some("ssh-mac"));
    assert!(hub.query.contains_key("wsTicket"));
    for selected in [None, Some(key("host", "other"))] {
        let stale = fixture
            .pool
            .run_until(panel.hub_access(&access, selected.as_ref(), &host));
        assert!(matches!(stale, Err(ClientError::SessionChanged)));
    }
    let replaced = access.clone();
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    let stale = fixture
        .pool
        .run_until(panel.hub_access(&replaced, Some(&fixture.key), &host));
    assert!(matches!(stale, Err(ClientError::SessionChanged)));
}

#[test]
fn watching_is_all_a_read_only_connection_gets() {
    let fixture = Fixture::new(&["orchestration:read"], true);
    let panel = fixture.panel();
    let access = panel.access().expect("read access");
    let hub = Sensitive(DeviceHubAccess::default());
    let stream = panel.stream(&access, hub, &device(), false);
    drop(stream);
    let mut fixture = fixture;
    let hub = Sensitive(DeviceHubAccess::default());
    let refused = fixture.pool.run_until(panel.set_android_fold(
        &access,
        Some(&fixture.key),
        &hub,
        &device(),
        FoldPosture::Closed,
    ));
    let error = refused.expect_err("folding needs operate");
    assert_eq!(
        error.message,
        "authorization denied for subscribeDeviceState"
    );
}

fn tool(installed: &[&str]) -> Value {
    json!({"requiredVersion":"2.0.0","installedVersions":installed,"runningVersion":null})
}

fn tools_state(update: Value, installed: &[&str]) -> DeviceServiceState {
    let mut state = state_value();
    state["supportsToolUpdate"] = update;
    state["supportsToolInspection"] = json!(true);
    state["hosts"] = json!([
        {"id":"local","label":"This machine","kind":"local","agentDeviceInstalled":true,"hubInstalled":true,
         "platforms":[],"tools":{"hub":tool(installed),"agent":tool(&["2.0.0"])}},
        {"id":"mac","label":"Mac","kind":"ssh","agentDeviceInstalled":true,"hubInstalled":true,
         "platforms":[],"tools":{"hub":tool(&[]),"agent":tool(&[])}}
    ]);
    serde_json::from_value(state).expect("tools state")
}

fn settings_session(fixture: &Fixture) -> crate::services::settings::devices::DeviceSession {
    fixture
        .runtime
        .settings_sessions()
        .device_session(&fixture.key.environment)
        .expect("device session")
}

#[test]
fn a_tool_update_is_offered_only_for_the_local_host_when_the_server_supports_it_and_a_version_is_missing()
 {
    use crate::services::settings::devices::{ToolActions, tool_actions};
    let offered = |state: &DeviceServiceState| tool_actions(state, &DeviceUpdateTool::Hub);
    assert_eq!(
        offered(&tools_state(json!(true), &["1.0.0"])),
        ToolActions {
            update: true,
            inspect: true
        }
    );
    // The required version is installed, or the server does not advertise updates.
    assert!(!offered(&tools_state(json!(true), &["1.0.0", "2.0.0"])).update);
    assert!(!offered(&tools_state(json!(null), &["1.0.0"])).update);
    assert!(!offered(&tools_state(json!(false), &["1.0.0"])).update);
    // The SSH host's missing tools do not count: the row is the local host's.
    assert!(
        !tool_actions(
            &tools_state(json!(true), &["2.0.0"]),
            &DeviceUpdateTool::Hub
        )
        .update
    );
    // Agent device is current on this host.
    assert!(
        !tool_actions(
            &tools_state(json!(true), &["1.0.0"]),
            &DeviceUpdateTool::Agent
        )
        .update
    );
}

#[test]
fn updating_a_tool_needs_operate_access_and_a_state_that_still_offers_the_update() {
    let mut fixture = Fixture::new(GRANTS, true);
    let session = settings_session(&fixture);
    let stale = tools_state(json!(true), &["2.0.0"]);
    let result = fixture
        .pool
        .run_until(session.update_tool(&stale, DeviceUpdateTool::Hub));
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    fixture.assert_no_commands();

    let current = tools_state(json!(true), &["1.0.0"]);
    fixture.server.reply(LIST, Ok(state_value()));
    fixture
        .pool
        .run_until(session.update_tool(&current, DeviceUpdateTool::Hub))
        .expect("update");
    assert_eq!(fixture.server.calls(LIST), [json!({"updateTool":"hub"})]);

    let mut watcher = Fixture::new(&["orchestration:read", "settings:write"], true);
    let session = settings_session(&watcher);
    let result = watcher
        .pool
        .run_until(session.update_tool(&current, DeviceUpdateTool::Hub));
    assert!(
        matches!(result, Err(ClientError::PermissionDenied { .. })),
        "{result:?}"
    );
    watcher.assert_no_commands();
}

#[test]
fn checking_versions_only_reads_and_needs_the_server_to_offer_it() {
    let mut fixture = Fixture::new(&["orchestration:read"], true);
    let session = settings_session(&fixture);
    let mut unsupported = tools_state(json!(true), &["1.0.0"]);
    unsupported.supports_tool_inspection = None;
    let result = fixture.pool.run_until(session.inspect_tools(&unsupported));
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    fixture.assert_no_commands();
    fixture.server.reply(LIST, Ok(state_value()));
    fixture
        .pool
        .run_until(session.inspect_tools(&tools_state(json!(true), &["1.0.0"])))
        .expect("inspect");
    assert_eq!(fixture.server.calls(LIST), [json!({"inspectOnly":true})]);
}

#[test]
fn the_settings_page_retries_a_failed_host_only_with_operate_access_and_advertised_support() {
    let mut fixture = Fixture::new(GRANTS, true);
    let session = settings_session(&fixture);
    let host = DeviceHostId::from("local");
    let mut failed = tools_state(json!(true), &["2.0.0"]);
    failed.hosts[0].tools = None;
    failed.host_statuses.insert(
        host.clone(),
        serde_json::from_value(json!({"status":"failed"})).expect("status"),
    );
    // Not advertised: nothing is sent.
    failed.supports_host_retry = None;
    let result = fixture
        .pool
        .run_until(session.retry_host(&failed, host.clone()));
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    fixture.assert_no_commands();
    failed.supports_host_retry = Some(Some(true));
    fixture.server.reply(LIST, Ok(state_value()));
    fixture
        .pool
        .run_until(session.retry_host(&failed, host.clone()))
        .expect("retry");
    assert_eq!(fixture.server.calls(LIST), [json!({"retryHostId":"local"})]);

    let mut watcher = Fixture::new(&["orchestration:read", "settings:write"], true);
    let session = settings_session(&watcher);
    let result = watcher.pool.run_until(session.retry_host(&failed, host));
    assert!(
        matches!(result, Err(ClientError::PermissionDenied { .. })),
        "{result:?}"
    );
    watcher.assert_no_commands();
}

#[test]
fn hub_requests_refuse_a_changed_selection_or_session_before_reaching_the_hub() {
    const CHANGED: &str = "Connection or selection changed. Review and try again.";
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let hub = Sensitive(DeviceHubAccess::default());
    let refusals = |fixture: &mut Fixture, access: &DeviceAccess, selected: Option<&ThreadKey>| {
        let pool = &mut fixture.pool;
        [
            pool.run_until(panel.save_screenshot(access, selected, hub.clone(), &device()))
                .expect_err("screenshot")
                .message,
            pool.run_until(panel.android_fold(access, selected, &hub, &device()))
                .expect_err("fold read")
                .message,
            pool.run_until(panel.set_android_fold(
                access,
                selected,
                &hub,
                &device(),
                FoldPosture::Opened,
            ))
            .expect_err("fold change")
            .message,
            pool.run_until(panel.ax_tree(access, selected, hub.clone(), &device()))
                .expect_err("ax tree")
                .message,
        ]
    };
    for selected in [
        None,
        Some(key("host", "other")),
        Some(key("other", "thread")),
    ] {
        assert_eq!(
            refusals(&mut fixture, &access, selected.as_ref()),
            [CHANGED; 4]
        );
    }
    let old = panel.access().expect("first session");
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    let current = Some(fixture.key.clone());
    assert_eq!(refusals(&mut fixture, &old, current.as_ref()), [CHANGED; 4]);
    assert!(fixture.server.hub().requests().is_empty());
}

#[test]
fn a_paste_reads_the_clipboard_text_cut_to_what_one_paste_sends() {
    use crate::platform::{HostReply, MimeData};
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let fake = fixture.server.platform().fake;
    let mime = |mime: &str, bytes: Vec<u8>| MimeData {
        mime: mime.into(),
        bytes,
    };
    fake.push_host(Ok(HostReply::Mime(vec![
        mime("image/png", vec![1, 2, 3]),
        mime("text/plain;charset=utf-8", "héllo".as_bytes().to_vec()),
    ])));
    assert_eq!(
        fixture.pool.run_until(panel.clipboard_text()).as_deref(),
        Some("héllo")
    );
    // A paste longer than 64 chunks of 300 bytes keeps its first 19,200 bytes, whole characters.
    let long = "é".repeat(crate::device_stream::MAX_TEXT_BYTES);
    fake.push_host(Ok(HostReply::Mime(vec![mime(
        "text/plain",
        format!("x{long}").into_bytes(),
    )])));
    let cut = fixture
        .pool
        .run_until(panel.clipboard_text())
        .expect("text");
    assert_eq!(cut.len(), crate::device_stream::MAX_TEXT_BYTES - 1);
    assert!(cut.starts_with("xé"));
    fake.push_host(Ok(HostReply::Mime(vec![mime("image/png", vec![1])])));
    assert_eq!(fixture.pool.run_until(panel.clipboard_text()), None);
    fake.push_host(Err(crate::platform::PlatformError::Denied("no".into())));
    assert_eq!(fixture.pool.run_until(panel.clipboard_text()), None);
}

#[test]
fn a_hub_ticket_minted_while_the_session_was_replaced_is_refused() {
    let mut fixture = Fixture::new(GRANTS, true);
    let panel = fixture.panel();
    let access = panel.access().expect("device access");
    let host: DeviceHostId = serde_json::from_value(json!("ssh-mac")).expect("host id");
    let held = fixture.server.defer_media_ticket();
    let mut call = panel
        .hub_access(&access, Some(&fixture.key), &host)
        .boxed_local();
    for _ in 0..4 {
        assert!(
            call.as_mut()
                .poll(&mut Context::from_waker(noop_waker_ref()))
                .is_pending()
        );
        fixture.pool.run_until_stalled();
    }
    fixture
        .pool
        .run_until(fixture.runtime.reconnect(&fixture.key.environment))
        .expect("reconnect while the ticket is minted");
    fixture.pool.run_until_stalled();
    held.send(()).expect("release the ticket");
    let answer = fixture.pool.run_until(call);
    assert!(
        matches!(answer, Err(ClientError::SessionChanged)),
        "{:?}",
        answer.map(|_| "a ticket")
    );

    // A grant revoked while the ticket is minted keeps the ticket from the panel.
    let access = panel.access().expect("the new session");
    let held = fixture.server.defer_media_ticket();
    let mut call = panel
        .hub_access(&access, Some(&fixture.key), &host)
        .boxed_local();
    for _ in 0..4 {
        assert!(
            call.as_mut()
                .poll(&mut Context::from_waker(noop_waker_ref()))
                .is_pending()
        );
        fixture.pool.run_until_stalled();
    }
    fixture
        .runtime
        .client(&fixture.key.environment)
        .expect("client")
        .session()
        .expect("session")
        .update_grants(crate::permissions::SessionGrants {
            scopes: ["settings:write".into()].into(),
            valid: true,
        });
    held.send(()).expect("release the ticket");
    let answer = fixture.pool.run_until(call);
    assert!(
        matches!(answer, Err(ClientError::PermissionDenied { .. })),
        "{:?}",
        answer.map(|_| "a ticket")
    );
}

#[test]
fn settings_device_commands_keep_typed_rejections() {
    let mut f = Fixture::new(GRANTS, true);
    for method in [LIST, CONFIGURE] {
        f.server.reply(
            method,
            Err(json!({
                "_tag": "DeviceOperationError",
                "operation": "managed tool",
                "reason": "request_failed",
                "exitCode": null,
                "cause": null
            })),
        );
    }
    let session = settings_session(&f);
    let state = tools_state(json!(true), &["1.0.0"]);
    let errors = f.pool.run_until(async {
        [
            session
                .update_tool(&state, DeviceUpdateTool::Hub)
                .await
                .expect_err("failed update"),
            session
                .configure(Some(true), None)
                .await
                .expect_err("failed configure"),
        ]
    });
    for error in errors {
        assert_eq!(
            error.to_string(),
            "Device managed tool failed: Could not communicate with device support. Try refreshing devices."
        );
    }
}

#[test]
fn settings_device_commands_distinguish_sent_and_unsent_disconnects() {
    let mut f = Fixture::new(GRANTS, true);
    let session = settings_session(&f);
    let hold = f.server.defer_reply(LIST);
    let state = tools_state(json!(true), &["1.0.0"]);
    let mut sent = pin!(session.update_tool(&state, DeviceUpdateTool::Hub));
    assert!(
        sent.as_mut()
            .poll(&mut Context::from_waker(noop_waker_ref()))
            .is_pending()
    );
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(LIST), [json!({"updateTool":"hub"})]);

    f.server.disconnect_sockets();
    let lost = f.pool.run_until(sent).expect_err("reply lost");
    drop(hold);
    let unsent = f
        .pool
        .run_until(session.configure(Some(true), None))
        .expect_err("stale configure");
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(LIST), [json!({"updateTool":"hub"})]);
    assert!(f.server.calls(CONFIGURE).is_empty());
    assert_eq!(
        lost.to_string(),
        "Connection lost. The change may not have applied."
    );
    assert_eq!(
        unsent.to_string(),
        "Connection or selection changed. Review and try again."
    );
}

#[test]
fn settings_and_preview_share_the_device_command_lane() {
    let mut f = Fixture::new(GRANTS, true);
    let panel = f.panel();
    let access = panel.access().expect("panel access");
    let session = settings_session(&f);
    let hold = f.server.defer_reply(CONFIGURE);
    f.server.reply(LIST, Ok(state_value()));
    let mut first = pin!(session.configure(Some(true), None));
    let mut second = pin!(panel.list(&access, Some(&f.key)));
    let mut cx = Context::from_waker(noop_waker_ref());
    assert!(first.as_mut().poll(&mut cx).is_pending());
    f.pool.run_until_stalled();
    assert_eq!(f.server.calls(CONFIGURE).len(), 1);
    assert!(second.as_mut().poll(&mut cx).is_pending());
    f.pool.run_until_stalled();
    assert!(
        f.server.calls(LIST).is_empty(),
        "list ran while configure was in flight"
    );
    hold.send(Ok(state_value())).expect("complete configure");
    f.pool.run_until(first).expect("configure");
    f.pool.run_until(second).expect("list");
    assert_eq!(f.server.calls(LIST), [json!({})]);
}

#[test]
fn settings_device_commands_refuse_an_old_session_before_sending() {
    let mut f = Fixture::new(GRANTS, true);
    let old = settings_session(&f);
    f.pool
        .run_until(f.runtime.reconnect(&f.key.environment))
        .expect("replace the session");
    let state = tools_state(json!(true), &["1.0.0"]);
    let errors = f.pool.run_until(async {
        [
            old.configure(Some(true), None)
                .await
                .expect_err("stale configure"),
            old.update_tool(&state, DeviceUpdateTool::Hub)
                .await
                .expect_err("stale update"),
            old.inspect_tools(&state)
                .await
                .expect_err("stale inspection"),
        ]
    });
    for error in errors {
        assert_eq!(
            error.to_string(),
            "Connection or selection changed. Review and try again."
        );
    }
    f.assert_no_commands();
}

#[test]
fn settings_configure_requires_only_settings_write() {
    let mut write_only = Fixture::new(&["settings:write"], true);
    write_only.server.reply(CONFIGURE, Ok(state_value()));
    let session = settings_session(&write_only);
    assert!(session.writable());
    write_only
        .pool
        .run_until(session.configure(Some(true), None))
        .expect("settings:write alone configures device support");
    assert_eq!(
        write_only.server.calls(CONFIGURE),
        [json!({"enabled": true, "onboardingCompleted": true})]
    );

    let mut read_only = Fixture::new(&["orchestration:read"], true);
    let session = settings_session(&read_only);
    assert!(!session.writable());
    let err = read_only
        .pool
        .run_until(session.configure(Some(true), None))
        .expect_err("orchestration:read without settings:write refuses configure");
    assert!(
        matches!(err, ClientError::PermissionDenied { .. }),
        "{err:?}"
    );
    read_only.assert_no_commands();
}
