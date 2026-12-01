use super::*;
use crate::state::nav::Route;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::sync::Mutex;
use t3_client::{
    ClientStore,
    composition::Spawner,
    permissions::SessionGrants,
    testing::{CallKind, environment::FakeEnvironment},
    types::{EnvironmentId, ThreadId},
    view_logic::shell::panels::PanelStore,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;

static FIXTURES: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Guard {
    SelectedFrame,
    CurrentFrame,
    CurrentStream,
    PendingCommand,
    RemovedDevice,
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    guard: usize,
}

fn snapshot(revision: i64) -> DeviceServiceState {
    serde_json::from_value(json!({
        "hostStatus":"ready","hostStatuses":{},
        "devices":[{"hostId":"local","id":"pixel","name":"Pixel","platform":"android","version":"35","booted":true,"physical":false}],
        "sessions":[],"hosts":[],"onboardingCompleted":true,"agentAccessEnabled":false,
        "hubBasePath":"/api/device-hub","revision":revision
    }))
    .expect("device state fixture")
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let guard = [
        Guard::SelectedFrame,
        Guard::CurrentFrame,
        Guard::CurrentStream,
        Guard::PendingCommand,
        Guard::RemovedDevice,
    ][props.guard];
    crate::theme::install(&Default::default());
    let tasks = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |task| tasks.spawn(task));
    let host = FakeEnvironment::new("host", spawner.clone());
    host.set_permissions(&["orchestration:read", "orchestration:operate"]);
    host.register("device.open", CallKind::Unary);
    host.register("device.list", CallKind::Unary);
    host.reply(
        "device.open",
        Err(json!({"_tag":"DeviceNotFoundError","hostId":"local","deviceId":"pixel"})),
    );
    host.reply(
        "device.list",
        Ok(serde_json::to_value(snapshot(1)).expect("state")),
    );
    let runtime = ClientRuntime::new(
        host.platform(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    let thread = ThreadKey {
        environment: EnvironmentId("host".into()),
        thread: ThreadId("thread".into()),
    };
    let navigator = Navigator::new(Route::Thread(thread.clone()));
    provide_context(navigator);
    let visible = computed(|| true);
    let panel = Panel::new(
        runtime.device_preview(thread.clone()),
        SurfaceContext {
            host: PanelHost::new(PanelStore::default(), |_| {}),
            thread: thread.clone(),
            visible,
            surface: computed(|| None),
        },
    );
    let ready = signal(false);
    let verified = signal(false);
    let pair = runtime.pair(host.pairing());
    let mut changes = runtime.changes();
    watch(async move {
        pair.await.expect("pair fake device host");
        while changes.next().await.is_some() {
            if let Connection::Ready(access) =
                panel.service.with(|service| Connection::read(service))
            {
                panel.connection.set(Connection::Ready(access.clone()));
                assert!(panel.receive_state(&access, Ok(snapshot(1))));
                ready.set(true);
                break;
            }
        }
    });
    on_key("f8", move |_| {
        let frame = panel.current_frame().expect("current device frame");
        match guard {
            Guard::SelectedFrame => {
                // Test before the selection effect can clear the previously accepted frame.
                navigator.open(Route::Thread(ThreadKey {
                    thread: ThreadId("other".into()),
                    ..thread.clone()
                }));
                assert!(
                    panel.current_frame().is_none(),
                    "the old selection is still readable"
                );
            }
            Guard::CurrentFrame | Guard::CurrentStream => {
                // The scope changes before the panel's connection notification is processed.
                runtime
                    .client(&thread.environment)
                    .expect("live client")
                    .session()
                    .expect("session")
                    .update_grants(SessionGrants {
                        valid: true,
                        scopes: ["orchestration:read".into()].into(),
                    });
                if guard == Guard::CurrentFrame {
                    assert!(
                        panel.current_frame().is_none(),
                        "old grants still expose the frame"
                    );
                } else {
                    assert!(
                        !panel.receive_state(&frame.access, Ok(snapshot(2))),
                        "the stale stream accepted another frame"
                    );
                    assert_eq!(
                        panel
                            .frame
                            .with(|frame| frame.as_ref().map(|frame| frame.state.revision)),
                        Some(1)
                    );
                }
            }
            Guard::PendingCommand => {
                // Deliver both handlers before the UI can disable its controls.
                panel.run(frame.access.clone(), Command::List);
                panel.run(frame.access, Command::Open(frame.state.devices[0].clone()));
                assert!(
                    panel.pending.with(|pending| matches!(
                        pending.as_ref().map(|pending| &pending.command),
                        Some(Command::List)
                    )),
                    "a second press replaced the pending command"
                );
            }
            Guard::RemovedDevice => {
                let device = frame.state.devices[0].clone();
                let mut next = snapshot(2);
                next.devices.clear();
                assert!(panel.receive_state(&frame.access, Ok(next)));
                panel.run(frame.access, Command::Open(device));
            }
        }
        if guard != Guard::RemovedDevice {
            verified.set(true);
        }
    });

    view()
        .child(when(ready, || text(t("Device fixture ready"))))
        .child(when(verified, || text(t("Device guard verified"))))
        .child(dynamic(move || {
            panel.error.get().map(|error| {
                assert!(
                    host.calls("device.open").is_empty(),
                    "a removed device reached the server"
                );
                text(t(&error))
            })
        }))
}

fn exercise(guard: Guard, result: &str) {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = Headless::start(EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1440.0), px(900.0)),
        ..EngineConfig::new(Root::new::<Fixture>(move || FixtureProps {
            guard: guard as usize,
        }))
    })
    .expect("headless device guard fixture");
    app.wait_for("Device fixture ready")
        .expect("connected fixture");
    app.press_key("f8").expect("exercise device guard");
    app.wait_for(result).expect("device guard verified");
}

#[test]
fn a_cached_frame_cannot_be_read_after_selection_changes() {
    exercise(Guard::SelectedFrame, "Device guard verified");
}

#[test]
fn a_cached_frame_cannot_be_read_after_operation_grants_change() {
    exercise(Guard::CurrentFrame, "Device guard verified");
}

#[test]
fn a_stream_frame_with_old_grants_cannot_replace_the_current_frame() {
    exercise(Guard::CurrentStream, "Device guard verified");
}

#[test]
fn two_presses_before_the_controls_disable_keep_the_first_command() {
    exercise(Guard::PendingCommand, "Device guard verified");
}

#[test]
fn a_click_from_the_old_list_cannot_open_a_removed_device() {
    exercise(
        Guard::RemovedDevice,
        "Connection or selection changed. Review and try again.",
    );
}
