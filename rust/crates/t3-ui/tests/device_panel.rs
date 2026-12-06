#![cfg(not(target_arch = "wasm32"))]

use futures::FutureExt;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::{Value, json};
use std::{rc::Rc, sync::Mutex};
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        device_hub::{HubReply, HubSocket},
        environment::{FakeEnvironment, NOW},
    },
    types::{EnvironmentId, ThreadId, ThreadKey},
    view_logic::shell::panels::DeviceTarget,
};
use t3_contracts::orchestration_v2::OrchestrationV2CreationSource;
use t3_ui::{
    app::provide_client_services,
    runtime::{Rt, host::Choice},
    screens::panel::{Action, PanelRegistry, SurfaceKind, panel_host, right_panel_tabs},
    state::nav::{Navigator, Route},
    ui::toast::{Position, toast_provider},
};

// A 100 × 200 grayscale PNG filled with black pixels.
fn png() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x64, 0x00, 0x00, 0x00, 0xc8, 0x01, 0x00, 0x00, 0x00, 0x00, 0x36,
        0x47, 0x79, 0x6c, 0x00, 0x00, 0x00, 0x19, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0xed, 0xc1,
        0x01, 0x0d, 0x00, 0x00, 0x00, 0xc2, 0xa0, 0xf7, 0x4f, 0x6d, 0x0f, 0x07, 0x14, 0x00, 0x00,
        0xfc, 0x1a, 0x0a, 0xf0, 0x00, 0x01, 0xff, 0x88, 0x8d, 0x7c, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ]
}

static FIXTURES: Mutex<()> = Mutex::new(());
const STATE: &str = "subscribeDeviceState";
const LIST: &str = "device.list";

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Devices,
    Setup,
    OldHost,
    SwitchThread,
    ReplaceSession,
    RetryHost,
    CloseAfterSwitch,
    ReadOnly,
    ReadOnlyActive,
    Restricted,
    EmptyStream,
    Mirror,
    Refused,
    Tools,
    FoldOk,
    FoldError,
    BadImage,
    InputDown,
    InputRefused,
    /// Android input sockets the hub closes with 1008 as soon as they open.
    InputClosedAtOnce,
    /// iOS input sockets the helper admits and the hub then closes with 4401 at once.
    InputClosedAtOnceIos,
    /// Two sockets closed at once, one that lasts and is then refused, then more closed at once.
    InputLastedThenRefused,
}

impl Scenario {
    fn mounts_active_device(self) -> bool {
        matches!(
            self,
            Self::CloseAfterSwitch
                | Self::ReadOnlyActive
                | Self::Mirror
                | Self::Refused
                | Self::Tools
                | Self::FoldOk
                | Self::FoldError
                | Self::BadImage
                | Self::InputDown
                | Self::InputRefused
                | Self::InputClosedAtOnce
                | Self::InputClosedAtOnceIos
                | Self::InputLastedThenRefused
        )
    }

    /// The input attempts after which the mirror should stop asking for tickets.
    fn input_bound(self) -> usize {
        match self {
            // The lasting socket's refusal starts the count over: two before it, four from it.
            Self::InputLastedThenRefused => 6,
            _ => 4,
        }
    }

    fn grants(self) -> &'static [&'static str] {
        match self {
            Self::Restricted => &["settings:write"],
            Self::ReadOnly | Self::ReadOnlyActive => &["orchestration:read"],
            _ => &[
                "orchestration:read",
                "orchestration:operate",
                "settings:write",
            ],
        }
    }
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    scenario: usize,
}

fn state(enabled: bool, onboarded: bool, open: bool) -> Value {
    let pixel = json!({"hostId":"mac","id":"pixel","platform":"android","name":"Pixel","version":"35","booted":open,"physical":false});
    let iphone = json!({"hostId":"mac","id":"iphone","platform":"ios","name":"iPhone","version":"18","booted":true,"physical":false});
    let mut sessions = vec![session("other")];
    if open {
        sessions.push(session("thread"));
    }
    json!({
        "hostStatus": if enabled { "idle" } else { "disabled" },
        "hostStatuses": {"mac":{"status":"ready"}},
        "devices":[pixel,iphone], "sessions":sessions,
        "bootingDevices":[{"hostId":"mac","id":"other","platform":"android","name":"Foreign device boot","version":"35","booted":false,"physical":false,"threadId":"other"}],
        "onboardingCompleted":onboarded, "agentAccessEnabled":false, "hubBasePath":"/api/device-hub","revision":1,
        "hosts":[
            {"id":"local","label":"This machine","kind":"local","agentDeviceInstalled":false,"hubInstalled":false,
                "platforms":[{"platform":"ios","available":false,"reason":"Xcode is missing"}]},
            {"id":"mac","label":"Remote Mac","kind":"ssh","agentDeviceInstalled":false,"hubInstalled":true,
                "platforms":[{"platform":"ios","available":true},{"platform":"android","available":true}]}
        ]
    })
}

fn detail(network: bool) -> Value {
    json!({"hostId":"mac","deviceId":"pixel","readAt":NOW,
        "foregroundApp":{"id":"com.example.app"},
        "settings":{"appearance":"light","textSize":"default","reduceMotion":false,
            "networkEnabled":network}})
}

fn session(thread: &str) -> Value {
    json!({"hostId":"mac","deviceId":"pixel","threadId":thread,"platform":"android","openedAt":NOW})
}

#[component]
fn Fixture(props: FixtureProps) -> impl IntoElement {
    let scenario = match props.scenario {
        0 => Scenario::Devices,
        1 => Scenario::Setup,
        2 => Scenario::OldHost,
        3 => Scenario::SwitchThread,
        4 => Scenario::ReplaceSession,
        5 => Scenario::RetryHost,
        6 => Scenario::CloseAfterSwitch,
        7 => Scenario::ReadOnly,
        8 => Scenario::ReadOnlyActive,
        9 => Scenario::Restricted,
        10 => Scenario::EmptyStream,
        11 => Scenario::Mirror,
        12 => Scenario::Refused,
        13 => Scenario::Tools,
        14 => Scenario::FoldOk,
        15 => Scenario::FoldError,
        16 => Scenario::BadImage,
        17 => Scenario::InputDown,
        18 => Scenario::InputRefused,
        19 => Scenario::InputClosedAtOnce,
        20 => Scenario::InputClosedAtOnceIos,
        21 => Scenario::InputLastedThenRefused,
        _ => panic!("unknown fixture"),
    };
    t3_ui::theme::install(&Default::default());
    let owner = Owner::current();
    let run: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        });
    });
    let host_server = FakeEnvironment::new("host", run.clone());
    let socket = HubSocket::default();
    host_server.set_permissions(scenario.grants());
    let ok = state(true, true, false);
    let verified = signal(false);
    // InputRefused: the input attempts have reached their bound, and the screenshots by then.
    let bounded = signal(false);
    let shots_at_bound = stored(0_usize);
    // The input-refusal scenarios: the tickets minted and input sockets tried so far.
    let input_counts = signal(None::<(usize, usize)>);
    let key = stored(ThreadKey {
        environment: EnvironmentId("host".into()),
        thread: ThreadId("thread".into()),
    });
    let navigator = Navigator::new(Route::Thread(key.get()));
    provide_context(navigator);
    if scenario != Scenario::OldHost {
        host_server.register(STATE, CallKind::Stream);
        for method in [
            LIST,
            "device.configure",
            "device.open",
            "device.close",
            "device.shutdown",
            "device.detail",
            "device.action",
        ] {
            host_server.register(method, CallKind::Unary);
        }
        for _ in 0..5 {
            host_server.reply(LIST, Ok(ok.clone()));
        }
    }
    match scenario {
        Scenario::Devices | Scenario::SwitchThread | Scenario::ReplaceSession => {
            host_server.stream_snapshot(STATE, vec![ok.clone()]);
            if scenario == Scenario::Devices {
                host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
                host_server.stream_snapshot(STATE, vec![ok]);
            }
            let open = stored(Some(host_server.defer_reply("device.open")));
            host_server.reply("device.close", Ok(Value::Null));
            host_server.reply("device.shutdown", Ok(Value::Null));
            on_key("f8", move |_| {
                open.with(Option::take)
                    .expect("pending open")
                    .send(Ok(session("thread")))
                    .expect("open response received");
            });
            if scenario == Scenario::SwitchThread {
                on_key("f6", move |_| {
                    navigator.open(Route::Thread(ThreadKey {
                        thread: ThreadId("other".into()),
                        ..key.get()
                    }))
                });
            }
        }
        Scenario::Setup => {
            let updates = host_server.stream_updates(STATE);
            updates
                .unbounded_send(state(false, false, false))
                .expect("seed setup");
            host_server.reply("device.configure", Ok(state(true, false, false)));
            host_server.reply("device.configure", Ok(ok.clone()));
            let enabled = updates.clone();
            let before_enable = host_server.clone();
            on_key("f8", move |_| {
                assert!(
                    before_enable.calls(LIST).is_empty(),
                    "the disabled hub was probed"
                );
                enabled
                    .unbounded_send(state(true, false, false))
                    .expect("enable hub")
            });
            on_key("f7", move |_| {
                updates.unbounded_send(ok.clone()).expect("complete setup")
            });
        }
        Scenario::RetryHost => {
            let mut failed = ok;
            failed["hostStatuses"]["mac"] =
                json!({"status":"failed","detail":"Remote host refused startup"});
            let updates = host_server.stream_updates(STATE);
            updates.unbounded_send(failed.clone()).expect("failed host");
            failed["supportsHostRetry"] = json!(true);
            on_key("f8", move |_| {
                updates
                    .unbounded_send(failed.clone())
                    .expect("host now advertises retry")
            });
        }
        Scenario::CloseAfterSwitch => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            let close = stored(Some(host_server.defer_reply("device.close")));
            let started = host_server.clone();
            on_key("f6", move |_| {
                assert_eq!(started.calls("device.close").len(), 1);
                navigator.open(Route::Thread(ThreadKey {
                    thread: ThreadId("other".into()),
                    ..key.get()
                }));
            });
            on_key("f8", move |_| {
                close
                    .with(Option::take)
                    .expect("pending close")
                    .send(Ok(Value::Null))
                    .expect("close response received");
            });
        }
        Scenario::ReadOnly => {
            let mut read_only = ok;
            read_only["supportsHostRetry"] = json!(true);
            read_only["hostStatuses"]["local"] =
                json!({"status":"failed","detail":"Local device hub offline"});
            host_server.stream_snapshot(STATE, vec![read_only]);
        }
        Scenario::ReadOnlyActive => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            host_server.reply("device.detail", Ok(detail(false)));
            host_server.hub().push_still(HubReply::Body(png()));
            host_server.hub().push_socket(HubSocket::default());
        }
        Scenario::Refused => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            for _ in 0..10 {
                host_server
                    .hub()
                    .push_still(HubReply::Response(401, Vec::new()));
            }
        }
        Scenario::Mirror => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            let hub = host_server.hub();
            hub.push_still(HubReply::Body(png()));
            hub.push_socket(socket.clone());
            let fold = |posture: &str| {
                HubReply::Body(
                    json!({"ok":true,"fold":{"supported":true,"posture":posture,"hingeAngle":null}})
                        .to_string()
                        .into_bytes(),
                )
            };
            hub.push_for("/vendor/serve-emu/api/fold", fold("opened"));
            hub.push_for("/vendor/serve-emu/api/fold", fold("closed"));
            let capture = hub.clone();
            on_key("f7", move |_| capture.push_still(HubReply::Body(png())));
        }
        Scenario::FoldOk | Scenario::FoldError | Scenario::BadImage => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            let hub = host_server.hub();
            for _ in 0..12 {
                hub.push_still(HubReply::Body(png()));
                hub.push_for(
                    "/vendor/serve-emu/api/fold",
                    if scenario == Scenario::FoldError {
                        HubReply::Status(500)
                    } else {
                        HubReply::Body(br#"{"ok":true,"fold":{"supported":true,"posture":"opened","hingeAngle":180}}"#.to_vec())
                    },
                );
            }
            hub.push_socket(socket.clone());
            let platform = host_server.platform().fake;
            on_key("f7", move |_| platform.advance(300));
        }
        Scenario::InputDown => {
            // Frames keep coming, but no input socket ever opens.
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            for _ in 0..120 {
                host_server.hub().push_still(HubReply::Body(png()));
            }
            let platform = host_server.platform().fake;
            on_key("f7", move |_| platform.advance(300));
        }
        Scenario::InputRefused => {
            // An operator's grant, but the hub refuses every input socket by its status while the
            // screenshots (under the same ticket) keep coming: the connection may only watch.
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            let hub = host_server.hub();
            for _ in 0..200 {
                hub.push_still(HubReply::Body(png()));
            }
            for _ in 0..12 {
                hub.push_socket_error(t3_client::platform::PlatformError::SocketHandshakeClosed {
                    close: t3_client::platform::SocketClose {
                        code: 1006,
                        reason: String::new(),
                    },
                    http_status: Some(403),
                });
            }
            let platform = host_server.platform().fake;
            on_key("f7", move |_| platform.advance(300));
            on_key("f6", move |_| {
                if hub.socket_urls().len() >= 4 {
                    let _ = shots_at_bound.replace(hub.screenshot_requests());
                    bounded.set(true);
                }
            });
        }
        Scenario::InputClosedAtOnce
        | Scenario::InputClosedAtOnceIos
        | Scenario::InputLastedThenRefused => {
            // An operator's grant, but the hub lets each input socket open and closes it with a
            // refusal straight away, while the screenshots keep coming.
            let ios = scenario == Scenario::InputClosedAtOnceIos;
            let mut opened = state(true, true, true);
            if ios {
                opened["sessions"].as_array_mut().expect("sessions").push(
                    json!({"hostId":"mac","deviceId":"iphone","threadId":"thread",
                        "platform":"ios","openedAt":NOW}),
                );
            }
            host_server.stream_snapshot(STATE, vec![opened]);
            let hub = host_server.hub();
            for _ in 0..400 {
                hub.push_still(HubReply::Body(png()));
            }
            let refused_at_once = || {
                let socket = HubSocket::default();
                if ios {
                    // Admitted by the helper, then refused.
                    socket.admit();
                    socket.close(4401, "operate missing");
                } else {
                    socket.close(1008, "operate missing");
                }
                socket
            };
            let lasting = HubSocket::default();
            if scenario == Scenario::InputLastedThenRefused {
                hub.push_socket(refused_at_once());
                hub.push_socket(refused_at_once());
                hub.push_socket(lasting.clone());
                for _ in 0..3 {
                    hub.push_socket(refused_at_once());
                }
            } else {
                for _ in 0..4 {
                    hub.push_socket(refused_at_once());
                }
            }
            let platform = host_server.platform().fake;
            on_key("f7", move |_| platform.advance(300));
            let counted = host_server.clone();
            let bound = scenario.input_bound();
            on_key("f6", move |_| {
                let tickets = counted
                    .http_calls("POST", "/api/auth/websocket-ticket/media")
                    .len();
                let sockets = counted.hub().socket_urls().len();
                input_counts.set(Some((tickets, sockets)));
                if sockets >= bound {
                    bounded.set(true);
                }
            });
            // f5: the lasting socket is refused; or, after the bound, the hub would accept input
            // again (a socket that stays open), for the user's reconnect.
            let scripted = hub.clone();
            let accepting = socket.clone();
            let refused_lasting = stored(scenario != Scenario::InputLastedThenRefused);
            on_key("f5", move |_| {
                if !refused_lasting.get() {
                    let _ = refused_lasting.replace(true);
                    lasting.close(1008, "ticket expired");
                } else {
                    if ios {
                        accepting.admit();
                    }
                    scripted.push_socket(accepting.clone());
                }
            });
        }
        Scenario::Tools => {
            host_server.stream_snapshot(STATE, vec![state(true, true, true)]);
            host_server.reply("device.detail", Ok(detail(false)));
            for network in [true, true, true, true, true] {
                host_server.reply("device.action", Ok(detail(network)));
            }
            let hub = host_server.hub();
            hub.push_still(HubReply::Body(png()));
            hub.push_socket(socket.clone());
            let tree = json!({"nodes":[
                {"id":0,"bounds":{"left":0,"top":0,"right":100,"bottom":200}},
                {"id":1,"text":"Sign in","className":"android.widget.Button",
                    "bounds":{"left":10,"top":20,"right":60,"bottom":40}}]});
            for _ in 0..20 {
                hub.push_for(
                    "/vendor/serve-emu/api/accessibility",
                    HubReply::Body(tree.to_string().into_bytes()),
                );
            }
            let clipboard = host_server.platform().fake;
            on_key("f7", move |_| {
                clipboard.push_host(Ok(t3_client::platform::HostReply::Mime(vec![
                    t3_client::platform::MimeData {
                        mime: "text/plain".into(),
                        bytes: b"pasted text".to_vec(),
                    },
                ])))
            });
        }
        Scenario::EmptyStream => {
            drop(host_server.stream_updates(STATE));
            host_server.stream_snapshot(STATE, vec![ok]);
        }
        Scenario::OldHost | Scenario::Restricted => {}
    }
    let client_store = ClientStore::default();
    if scenario == Scenario::ReplaceSession {
        let store = client_store.clone();
        on_key("f6", move |_| {
            // Invalidate the session lease while the device request is in flight.
            store.begin_session(key.get().environment);
        });
    }
    let client = ClientRuntime::new(
        host_server.platform(),
        client_store.clone(),
        OrchestrationV2CreationSource::Web,
        run.clone(),
    );
    provide_context(Rt::new(
        client_store,
        Rc::new(client.clone()),
        Choice::Client,
    ));
    provide_client_services(&client);
    let host = panel_host();
    let registry = use_context::<PanelRegistry>().expect("workspace registry");
    let pair = client.pair(host_server.pairing());
    let paired = signal(false);
    run(async move {
        pair.await.expect("pair device fixture");
        paired.set(true);
    }
    .boxed_local());
    on_key("f9", move |_| {
        match scenario {
            Scenario::Devices => {
                assert_eq!(
                    host_server.calls("device.open"),
                    [
                        json!({"threadId":"thread","hostId":"mac","deviceId":"pixel","platform":"android"})
                    ]
                );
                assert_eq!(
                    host_server.calls("device.close"),
                    [
                        json!({"threadId":"thread","hostId":"mac","deviceId":"pixel","shutdown":true})
                    ]
                );
                assert_eq!(
                    host_server.calls("device.shutdown"),
                    [json!({"hostId":"mac","deviceId":"iphone","platform":"ios"})]
                );
                assert!(
                    host_server
                        .calls(LIST)
                        .iter()
                        .all(|payload| payload == &json!({}))
                );
            }
            Scenario::Setup => {
                assert_eq!(
                    host_server.calls("device.configure"),
                    [json!({"enabled":true}), json!({"onboardingCompleted":true})]
                );
                assert_eq!(
                    host_server.calls(LIST).len(),
                    1,
                    "one probe while setup is mounted"
                );
            }
            Scenario::RetryHost => {
                assert_eq!(
                    host_server.calls(LIST),
                    [json!({}), json!({"retryHostId":"mac"})]
                );
            }
            Scenario::OldHost | Scenario::Restricted => assert!(host_server.calls(LIST).is_empty()),
            Scenario::CloseAfterSwitch => {
                assert_eq!(host_server.calls("device.close").len(), 1);
                assert!(
                    host.panel(key.get()).with(|panel| panel
                        .surfaces
                        .iter()
                        .any(|surface| surface.id == "device:mac:pixel")),
                    "the late close dismissed the device tab"
                );
            }
            Scenario::ReadOnly | Scenario::EmptyStream => {}
            Scenario::ReadOnlyActive => {
                assert!(
                    host_server.calls("device.action").is_empty(),
                    "a watcher changed the device"
                );
                // A watcher never opens the input socket and never POSTs a capture it cannot use.
                assert!(
                    host_server.hub().socket_urls().is_empty(),
                    "a read-only session opened the input socket"
                );
            }
            Scenario::Refused => {
                // The first attempt and three renewals, then the panel stops asking.
                assert_eq!(host_server.hub().screenshot_requests(), 4);
                assert!(host_server.hub().socket_urls().is_empty());
            }
            Scenario::FoldOk | Scenario::FoldError => {
                let hub = host_server.hub();
                assert!(hub.screenshot_requests() >= 5, "still frames are arriving");
                let reads = hub
                    .requests()
                    .iter()
                    .filter(|request| request.method == "GET" && request.url.contains("/api/fold"))
                    .count();
                assert_eq!(reads, 1, "each frame must leave the fold read in place");
            }
            Scenario::InputDown => {
                let hub = host_server.hub();
                // About one screenshot per 300 ms step: polling never restarted.
                assert!(
                    hub.screenshot_requests() >= 12,
                    "{} screenshots",
                    hub.screenshot_requests()
                );
                // Attempts at 0, 1, 3, 7 and 15 s: an unexplained failure is retried past the
                // bound on refusals, backing off.
                assert_eq!(hub.socket_urls().len(), 5, "the input socket is retried");
            }
            Scenario::InputRefused => {
                let hub = host_server.hub();
                // The first socket and one for each of three renewed tickets, then none.
                assert_eq!(hub.socket_urls().len(), 4, "{:?}", hub.socket_urls());
                assert_eq!(
                    host_server
                        .http_calls("POST", "/api/auth/websocket-ticket/media")
                        .len(),
                    4,
                    "the watch-only mirror minted another ticket"
                );
                assert!(
                    hub.screenshot_requests() >= shots_at_bound.get() + 15,
                    "the picture stopped at {} screenshots ({} at the bound)",
                    hub.screenshot_requests(),
                    shots_at_bound.get()
                );
            }
            Scenario::InputClosedAtOnce
            | Scenario::InputClosedAtOnceIos
            | Scenario::InputLastedThenRefused => {
                // The user reconnected once the mirror stopped asking: one more ticket, and an
                // input socket under it that the hub kept open.
                let bound = scenario.input_bound();
                assert_eq!(host_server.hub().socket_urls().len(), bound + 1);
                assert_eq!(
                    host_server
                        .http_calls("POST", "/api/auth/websocket-ticket/media")
                        .len(),
                    bound + 1
                );
                // The Home press went out on the accepted socket (iOS sends it as a key packet).
                let sent = socket.sent_json();
                if scenario == Scenario::InputClosedAtOnceIos {
                    assert_eq!(socket.sent().len(), 1, "{sent:?}");
                } else {
                    assert_eq!(sent, [json!({"type":"home"})]);
                }
            }
            Scenario::BadImage => {
                assert_eq!(host_server.hub().screenshot_requests(), 1);
                assert!(socket.closed_by_client(), "the input socket should close");
            }
            Scenario::Tools => {
                assert_eq!(
                    host_server.calls("device.action"),
                    [
                        json!({"type":"setToggle","setting":"networkEnabled","value":true,
                            "hostId":"mac","deviceId":"pixel"}),
                        json!({"type":"terminateApp","appId":"com.example.app",
                            "hostId":"mac","deviceId":"pixel"}),
                        json!({"type":"openUrl","url":"myapp://home",
                            "hostId":"mac","deviceId":"pixel"}),
                        json!({"type":"setLocation","latitude":35.6762,"longitude":139.6503,
                            "hostId":"mac","deviceId":"pixel"}),
                        json!({"type":"setPermission","appId":"com.example.app",
                            "permission":"camera","decision":"grant",
                            "hostId":"mac","deviceId":"pixel"}),
                    ]
                );
                let texts: Vec<_> = socket
                    .sent_json()
                    .into_iter()
                    .filter(|message| message["type"] == "text")
                    .collect();
                assert_eq!(texts, [json!({"type":"text","text":"pasted text"})]);
                assert!(host_server.hub().requests().iter().any(|request| {
                    request.method == "GET"
                        && request
                            .url
                            .contains("/vendor/serve-emu/api/accessibility?device=pixel")
                }));
            }
            Scenario::Mirror => {
                let sent = socket.sent_json();
                assert_eq!(
                    sent,
                    [
                        json!({"type":"home"}),
                        json!({"type":"back"}),
                        json!({"type":"recents"})
                    ]
                );
                let urls = host_server.hub().socket_urls();
                assert_eq!(urls.len(), 1);
                assert!(
                    urls[0].contains("/vendor/serve-emu/ws?device="),
                    "{}",
                    urls[0]
                );
                let folds: Vec<_> = host_server
                    .hub()
                    .requests()
                    .into_iter()
                    .filter(|request| request.url.contains("/vendor/serve-emu/api/fold"))
                    .map(|request| (request.method, request.body))
                    .collect();
                assert_eq!(
                    folds,
                    [
                        ("GET".to_owned(), Vec::new()),
                        ("POST".to_owned(), br#"{"posture":"closed"}"#.to_vec()),
                        // The posture is read again once the change settles.
                        ("GET".to_owned(), Vec::new()),
                    ]
                );
                // Polling asked for a frame and the capture asked for another.
                assert!(host_server.hub().screenshot_requests() >= 2);
            }
            Scenario::SwitchThread | Scenario::ReplaceSession => {
                assert_eq!(host_server.calls("device.open").len(), 1);
                assert!(!host.panel(key.get()).with(|panel| {
                    panel
                        .surfaces
                        .iter()
                        .any(|surface| surface.id.starts_with("device:"))
                }));
            }
        }
        verified.set(true);
    });
    let panel = host.panel(key.get());
    toast_provider(
        view()
            .w_full()
            .h_full()
            .child(when(paired, move || {
                nsh_base::button()
                    .accessibility_label("Mount device panel")
                    .on_press(move || {
                        if scenario.mounts_active_device() {
                            let ios = scenario == Scenario::InputClosedAtOnceIos;
                            host.apply(
                                &key.get(),
                                Action::OpenDevice {
                                    target: DeviceTarget {
                                        host_id: "mac".into(),
                                        device_id: if ios { "iphone" } else { "pixel" }.into(),
                                        platform: if ios { "ios" } else { "android" }.into(),
                                        name: if ios { "iPhone" } else { "Pixel" }.into(),
                                    },
                                    automatic: false,
                                },
                            );
                        } else {
                            registry.open(SurfaceKind::Device, &key.get());
                        }
                    })
                    .child(text("Mount device panel"))
            }))
            .child(when(verified, || text("Verified device requests")))
            .child(when(bounded, || text("Input attempts reached the bound")))
            .child(dynamic(move || {
                input_counts
                    .get()
                    .map(|(tickets, sockets)| text(format!("Input counts t={tickets} s={sockets}")))
            }))
            .child(when(
                move || panel.with(|p| p.is_open),
                move || {
                    // The shell gives the panel a definite height; so does the fixture.
                    view()
                        .app_class(t3_ui::theme::tw("flex w-full flex-col"))
                        .h(px(800.0))
                        .child(right_panel_tabs(host, key.get(), registry, view()))
                },
            )),
        Position::BottomRight,
    )
}

fn app(scenario: Scenario) -> Headless {
    let root = Root::new::<Fixture>(move || FixtureProps {
        scenario: scenario as usize,
    });
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(1440.0), px(900.0)),
        ..EngineConfig::new(root)
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("headless device panel");
    app.wait_for("role:button[Mount device panel]")
        .expect("paired host");
    app.press("role:button[Mount device panel]")
        .expect("open registered Device");
    app
}

fn verify(app: &mut Headless) {
    app.press_key("f9").expect("check wire calls");
    app.wait_for("Verified device requests")
        .expect("verified fixture");
}

#[test]
fn discovery_opens_refreshes_and_powers_off_devices_on_the_selected_host() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Devices);
    app.wait_for("Android Emulators")
        .expect("remote host counts as ready");
    app.wait_for("iOS Simulators").expect("iOS group");
    app.wait_for("Remote Mac · 35 · Stopped")
        .expect("host, version and state");
    assert!(!app.screen().shows("Foreign device boot"));
    app.press("role:button[Refresh devices]")
        .expect("refresh devices");
    app.press("role:button[Start Pixel]").expect("open Pixel");
    app.wait_for("Starting device…").expect("pending device");
    app.press_key("f8").expect("reply to open");
    app.wait_for("role:button[More device actions]")
        .expect("open device tab scoped to the thread");
    app.press("role:button[More device actions]")
        .expect("device actions");
    app.press("role:menuitem[Power off device]")
        .expect("close and power off Pixel");
    app.press("role:button[Mount device panel]")
        .expect("reopen discovery");
    app.wait_for("role:button[Power off iPhone]")
        .expect("running device can be powered off");
    app.press("role:button[Power off iPhone]")
        .expect("power off running device directly");
    verify(&mut app);
}

#[test]
fn setup_walks_through_remote_readiness_and_finishes() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    assert!(
        app.screen()
            .matches("role:switch[Enable device hub]")
            .expect("switch selector")
    );
    app.press("role:switch[Enable device hub]")
        .expect("enable hub");
    app.press_key("f8").expect("host is ready");
    app.wait_for("Device hub is ready.")
        .expect("remote readiness");
    app.press("role:button[Continue]")
        .expect("step to simulator support");
    app.wait_for("Check simulator support")
        .expect("second step");
    app.wait_for("iOS unavailable")
        .expect("local host availability");
    app.wait_for("iOS available")
        .expect("remote host availability");
    app.press("role:button[Continue]")
        .expect("step to agent access");
    app.wait_for("role:switch[Allow agents to control devices]")
        .expect("agent access switch");
    app.press("role:button[Done]").expect("complete setup");
    app.press_key("f7").expect("onboarded snapshot");
    app.wait_for("Android Emulators")
        .expect("wizard returns to device list");
    verify(&mut app);
}

#[test]
fn an_older_host_reaches_the_retryable_availability_error() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::OldHost);
    app.wait_for("The environment request failed.")
        .expect("unsupported stream error");
    app.wait_for("role:button[Retry]").expect("explicit retry");
    assert!(!app.screen().shows("Set up devices"));
    assert!(
        !app.screen()
            .matches("role:button[Refresh devices]")
            .expect("refresh selector")
    );
    verify(&mut app);
}

fn late_open(scenario: Scenario) {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(scenario);
    app.wait_for("role:button[Start Pixel]")
        .expect("device list");
    app.press("role:button[Start Pixel]").expect("open device");
    app.wait_for("Starting device…").expect("pending mutation");
    app.press_key("f6")
        .expect("replace the selection or session");
    app.wait_for("Finding devices…")
        .expect("old frame is hidden");
    if scenario == Scenario::ReplaceSession {
        app.wait_for("Connection lost. The change may not have applied.")
            .expect("an in-flight open has ambiguous delivery");
    } else {
        app.press_key("f8").expect("receive old reply");
    }
    verify(&mut app);
}

#[test]
fn a_late_open_cannot_activate_a_device_after_switching_threads() {
    late_open(Scenario::SwitchThread);
}

#[test]
fn replacing_a_session_during_open_reports_unknown_delivery() {
    late_open(Scenario::ReplaceSession);
}

#[test]
fn escape_dismisses_device_setup() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    app.press_key("Escape")
        .expect("dismiss setup from the keyboard");
    app.wait_for_gone("Set up devices", std::time::Duration::from_secs(3))
        .expect("device setup dismissed");
    app.wait_for("id:panel-surface-launcher")
        .expect("launcher remains open");
    assert!(
        !app.screen()
            .matches("role:switch[Enable device hub]")
            .expect("switch selector")
    );
}

#[test]
fn failed_host_retry_only_appears_when_the_server_advertises_it() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::RetryHost);
    app.wait_for("Remote host refused startup")
        .expect("host status detail");
    assert!(
        !app.screen()
            .matches("role:button[Retry]")
            .expect("retry selector")
    );
    app.press_key("f8").expect("server announces retry support");
    app.wait_for("role:button[Retry]")
        .expect("host retry becomes available");
    app.press("role:button[Retry]")
        .expect("retry the failed host");
    verify(&mut app);
}

#[test]
fn dismissing_setup_with_cancel_leaves_the_launcher_open() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Setup);
    app.wait_for("Set up devices").expect("setup wizard");
    app.press("role:button[Cancel]").expect("cancel setup");
    app.wait_for("id:panel-surface-launcher")
        .expect("launcher remains open");
}

#[test]
fn a_clean_eof_before_the_first_snapshot_offers_a_working_retry() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::EmptyStream);
    app.wait_for("The environment request failed.")
        .expect("a completed stream without data is unavailable");
    app.press("role:button[Retry]").expect("subscribe again");
    app.wait_for("Android Emulators")
        .expect("snapshot from the new subscription");
}

#[test]
fn a_restricted_session_has_no_stream_retry_control() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Restricted);
    app.wait_for("The environment request failed.")
        .expect("read access required");
    assert!(
        !app.screen()
            .matches("role:button[Retry]")
            .expect("retry selector")
    );
    verify(&mut app);
}

fn refuses_press(app: &mut Headless, selector: &str) {
    app.wait_for(selector).expect("operation is visible");
    let error = app
        .press(selector)
        .expect_err("read-only control refuses input");
    assert!(error.contains("disabled"), "{selector}: {error}");
}

#[test]
fn a_read_only_device_list_disables_host_retry_open_and_shutdown() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::ReadOnly);
    app.wait_for("Local device hub offline")
        .expect("failed host status");
    refuses_press(&mut app, "role:button[Retry]");
    refuses_press(&mut app, "role:button[Start Pixel]");
    refuses_press(&mut app, "role:button[Power off iPhone]");
}

#[test]
fn a_read_only_open_tab_disables_power_off() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::ReadOnlyActive);
    app.wait_for("role:button[More device actions]")
        .expect("active device");
    app.press("role:button[More device actions]")
        .expect("device actions");
    refuses_press(&mut app, "role:menuitem[Power off device]");
}

#[test]
fn a_late_power_off_does_not_dismiss_a_tab_after_switching_threads() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::CloseAfterSwitch);
    app.wait_for("role:button[More device actions]")
        .expect("active device");
    app.press("role:button[More device actions]")
        .expect("device actions");
    app.press("role:menuitem[Power off device]")
        .expect("power off the device");
    app.press_key("f6")
        .expect("switch threads with a pending close");
    app.wait_for("Finding devices…").expect("old thread hidden");
    app.press_key("f8").expect("deliver close response");
    verify(&mut app);
}

/// Presses `selector` once it can be: the rail stays disabled until the input socket is up.
fn press_when_enabled(app: &mut Headless, selector: &str) {
    for _ in 0..100 {
        if app.press(selector).is_ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("{selector} never became pressable");
}

#[test]
fn an_operator_drives_the_mirror_through_the_rail() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Mirror);
    app.wait_for("role:button[Home]").expect("rail");
    press_when_enabled(&mut app, "role:button[Home]");
    app.press("role:button[Back]").expect("back");
    app.press("role:button[Recents]").expect("recents");
    app.wait_for("role:button[Fold device]")
        .expect("fold controls once the hub reports a foldable");
    press_when_enabled(&mut app, "role:button[Fold device]");
    app.wait_for("role:button[Fold device]")
        .expect("fold settled");
    app.press_key("f7").expect("script the capture");
    // The capture button waits for the first frame.
    for _ in 0..100 {
        if app.press("role:button[Save screenshot]").is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // The fake host cannot write files, which the panel says instead of dropping the capture.
    app.wait_for("This device cannot save screenshots. Try again from the web app.")
        .expect("capture finished");
    verify(&mut app);
}

#[test]
fn a_watching_session_cannot_drive_the_mirror() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::ReadOnlyActive);
    app.wait_for("role:button[More device actions]")
        .expect("active device");
    std::thread::sleep(std::time::Duration::from_millis(500));
    refuses_press(&mut app, "role:button[Home]");
    refuses_press(&mut app, "role:button[Back]");
    // The tools open, but a watcher's controls stay disabled once the settings arrive.
    app.press("role:button[Device tools]").expect("open tools");
    app.wait_for("role:switch[Network]").expect("tools");
    app.wait_for_gone(
        "Reading device settings…",
        std::time::Duration::from_secs(10),
    )
    .expect("settings read");
    refuses_press(&mut app, "role:switch[Network]");
    refuses_press(&mut app, "role:button[Terminate]");
    verify(&mut app);
}

#[test]
fn a_hub_that_keeps_refusing_tickets_is_asked_a_bounded_number_of_times() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Refused);
    app.wait_for("Device hub access was refused. Reconnect to try again.")
        .expect("the panel gives up");
    app.wait_for("role:button[Reconnect]")
        .expect("and offers a retry");
    verify(&mut app);
}

#[test]
fn an_operator_changes_the_device_through_its_tools() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::Tools);
    app.wait_for("role:button[Home]").expect("rail");
    press_when_enabled(&mut app, "role:button[Home]");
    app.press("role:button[Device tools]").expect("open tools");
    app.wait_for("Tools").expect("tools panel");
    press_when_enabled(&mut app, "role:switch[Network]");
    press_when_enabled(&mut app, "role:button[Terminate]");
    app.type_text("text:https://… or myapp://", "myapp://home")
        .expect("url");
    press_when_enabled(&mut app, "role:button[Open]");
    press_when_enabled(&mut app, "role:button[Location preset]");
    app.press("role:menuitem[Tokyo]").expect("preset");
    // The permission goes to the foreground app when no app id is typed.
    press_when_enabled(&mut app, "role:button[Grant]");
    // The overlay draws the hub's accessibility frames over the mirror, once it is on.
    assert!(
        !app.screen().shows("Sign in"),
        "the overlay drew before it was on"
    );
    press_when_enabled(&mut app, "role:switch[Overlay element frames]");
    app.wait_for("Sign in").expect("overlay label");
    // A paste chord sends the clipboard's text to the emulator.
    app.press_key("f7").expect("script the clipboard");
    // A touch on the screen focuses it, as a click does in the browser.
    app.drag(
        "id:device-frame",
        Point {
            x: px(4.0),
            y: px(4.0),
        },
    )
    .expect("focus the screen");
    app.press_key("ctrl+v").expect("paste");
    verify(&mut app);
}

fn fold_during_frames(scenario: Scenario) {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(scenario);
    app.wait_for("id:device-image").expect("first frame");
    for _ in 0..6 {
        app.press_key("f7").expect("advance the screenshot clock");
        app.settle();
    }
    verify(&mut app);
}

#[test]
fn frames_do_not_restart_the_fold_read_after_success() {
    fold_during_frames(Scenario::FoldOk);
}

#[test]
fn frames_do_not_interrupt_the_fold_read_backoff() {
    fold_during_frames(Scenario::FoldError);
}

#[test]
fn a_decode_failure_ends_the_stream_and_offers_reconnect() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::BadImage);
    app.wait_for("id:device-image")
        .expect("frame reaches the renderer");
    app.fail_images("data:*").expect("platform decode failure");
    app.wait_for("Could not display the device stream. Reconnect to try again.")
        .expect("decode failure shown");
    app.wait_for("role:button[Reconnect]")
        .expect("retry control");
    app.press_key("f7")
        .expect("advance past the screenshot interval");
    verify(&mut app);
}

/// R2-8: a hub whose input socket keeps failing still mirrors the screen at the polling rate, with
/// the input banner over it, as `DeviceStreamView.tsx` shows an input-only socket's failure.
#[test]
fn a_failing_input_socket_keeps_the_mirror_streaming() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::InputDown);
    app.wait_for("id:device-image").expect("first frame");
    app.wait_for("Input disconnected (input socket refused), reconnecting…")
        .expect("the input banner over the picture");
    for _ in 0..55 {
        app.press_key("f7").expect("advance the hub clock");
        app.next_change(std::time::Duration::from_millis(100))
            .expect("apply the step");
        assert_eq!(
            app.screen().matches("Connecting video…"),
            Ok(false),
            "the picture went back to connecting"
        );
        assert_eq!(app.screen().matches("id:device-image"), Ok(true));
    }
    verify(&mut app);
}

/// A connection the hub will not let operate (its input socket refused by status while the
/// screenshots under the same ticket succeed) renews its ticket a bounded number of times, then
/// watches on under the last ticket without the input socket or the reconnecting banner.
#[test]
fn a_refused_input_socket_stops_renewing_and_keeps_the_picture() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::InputRefused);
    app.wait_for("id:device-image").expect("first frame");
    // Each renewal waits a second of real time; the fake clock drives the picture.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !app.screen().shows("Input attempts reached the bound") {
        assert!(
            std::time::Instant::now() < deadline,
            "the input socket was not tried four times"
        );
        app.press_key("f7").expect("advance the hub clock");
        app.press_key("f6").expect("check the attempts");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Long enough for two more renewals, if any were coming.
    for _ in 0..25 {
        app.press_key("f7").expect("advance the hub clock");
        app.next_change(std::time::Duration::from_millis(100))
            .expect("apply the step");
    }
    std::thread::sleep(std::time::Duration::from_millis(2_500));
    app.press_key("f7").expect("advance the hub clock");
    app.settle();
    assert_eq!(app.screen().matches("id:device-image"), Ok(true));
    let texts = app.screen().texts();
    assert!(
        !texts.iter().any(|text| text.contains("reconnecting")),
        "a banner promised a reconnect: {texts:?}"
    );
    assert!(!app.screen().shows("Device hub access was refused"));
    verify(&mut app);
}

/// Drives the fake clock until the input attempts reach the scenario's bound, then long enough
/// for two more renewals (each waits a second of real time) if any were coming, and reads the
/// tickets and sockets so far.
fn run_to_input_bound(app: &mut Headless) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(45);
    while !app.screen().shows("Input attempts reached the bound") {
        assert!(
            std::time::Instant::now() < deadline,
            "the input socket was not tried to the bound: {:?}",
            app.screen().texts()
        );
        app.press_key("f7").expect("advance the hub clock");
        app.press_key("f6").expect("count the attempts");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for _ in 0..25 {
        app.press_key("f7").expect("advance the hub clock");
        app.next_change(std::time::Duration::from_millis(100))
            .expect("apply the step");
    }
    std::thread::sleep(std::time::Duration::from_millis(2_500));
    app.press_key("f7").expect("advance the hub clock");
    app.press_key("f6").expect("count the attempts");
    app.settle();
    app.screen()
        .texts()
        .into_iter()
        .find(|text| text.starts_with("Input counts"))
        .expect("the counts")
        .to_owned()
}

/// Once watching only, the panel says why and offers a reconnect; the reconnect tries input
/// again under a fresh ticket, and once the hub keeps the socket open the mirror operates.
fn reconnect_from_watch_only(app: &mut Headless) {
    assert_eq!(app.screen().matches("id:device-image"), Ok(true));
    app.wait_for("Input refused. Showing the screen only.")
        .expect("the watch-only notice");
    let texts = app.screen().texts();
    assert!(
        !texts.iter().any(|text| text.contains("reconnecting")),
        "a banner promised a reconnect: {texts:?}"
    );
    app.press_key("f5").expect("the hub accepts input again");
    app.press("role:button[Reconnect]")
        .expect("the notice's reconnect");
    press_when_enabled(app, "role:button[Home]");
    assert_eq!(
        app.screen()
            .matches("Input refused. Showing the screen only."),
        Ok(false)
    );
    verify(app);
}

/// A hub that refuses input by closing each socket as soon as it opens (Android with 1008, iOS
/// after admission with 4401) is held to the same bound as one that refuses the upgrade: the
/// moment the socket was open does not restart the count.
#[test]
fn an_input_socket_closed_as_soon_as_it_opens_stops_renewing_at_the_bound() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    for scenario in [Scenario::InputClosedAtOnce, Scenario::InputClosedAtOnceIos] {
        let mut app = app(scenario);
        app.wait_for("id:device-image").expect("first frame");
        assert_eq!(run_to_input_bound(&mut app), "Input counts t=4 s=4");
        reconnect_from_watch_only(&mut app);
    }
}

/// A socket that stays open for the stable time proves the connection may operate, so its later
/// refusal (an expired ticket, say) starts the count over; the refusals before it do not carry on.
#[test]
fn an_input_socket_refused_after_it_lasted_starts_the_count_over() {
    let _fixture = FIXTURES.lock().unwrap_or_else(|error| error.into_inner());
    let mut app = app(Scenario::InputLastedThenRefused);
    app.wait_for("id:device-image").expect("first frame");
    // Two sockets refused at once, then the third stays open.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        app.press_key("f7").expect("advance the hub clock");
        app.press_key("f6").expect("count the attempts");
        app.settle();
        if app.screen().shows("Input counts t=3 s=3") && app.press("role:button[Home]").is_ok() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the third socket did not connect: {:?}",
            app.screen().texts()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    // Past the stable time on the hub's clock, then the hub refuses it.
    for _ in 0..20 {
        app.press_key("f7").expect("advance the hub clock");
        app.next_change(std::time::Duration::from_millis(100))
            .expect("apply the step");
    }
    app.press_key("f5").expect("refuse the lasting socket");
    assert_eq!(run_to_input_bound(&mut app), "Input counts t=6 s=6");
    reconnect_from_watch_only(&mut app);
}
