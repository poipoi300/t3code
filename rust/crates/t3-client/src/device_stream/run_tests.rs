use super::*;
use crate::{
    device::{DeviceHubAccess, DeviceTarget, StreamStatus},
    device_stream::frame::{
        MAX_CONTROL_BYTES, MAX_FRAME_BYTES,
        tests::{jpeg, png},
    },
    testing::device_hub::{HubPlatform, HubReply, HubSocket},
};
use futures::{executor::LocalPool, task::LocalSpawnExt};
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use t3_contracts::device::DevicePlatform;
use t3_rpc::Frame;

struct Harness {
    pool: LocalPool,
    platform: HubPlatform,
    states: Rc<RefCell<Vec<StreamState>>>,
    end: Rc<RefCell<Option<StreamEnd>>>,
    inputs: InputSender,
}

fn target(platform: DevicePlatform) -> DeviceTarget {
    DeviceTarget {
        platform,
        device_id: "emulator-5554".into(),
        access: DeviceHubAccess {
            http_base: "http://hub.test/api/device-hub".into(),
            ws_base: "ws://hub.test/api/device-hub".into(),
            query: [
                ("hostId".to_owned(), "local".to_owned()),
                ("wsTicket".to_owned(), "ticket-secret".to_owned()),
            ]
            .into(),
            credentials: false,
        },
        prefer_mjpeg: false,
        panel_id: None,
        video_only: false,
        serve_sim_only: false,
    }
}

impl Harness {
    fn start(platform: DevicePlatform) -> Self {
        Self::start_with(target(platform), HubPlatform::default())
    }

    fn start_with(target: DeviceTarget, hub: HubPlatform) -> Self {
        let pool = LocalPool::new();
        let states = Rc::new(RefCell::new(Vec::new()));
        let end = Rc::new(RefCell::new(None));
        let (inputs, receiver) = input_channel();
        let harness = Self {
            pool,
            platform: hub.clone(),
            states: states.clone(),
            end: end.clone(),
            inputs,
        };
        let seen = states.clone();
        harness
            .pool
            .spawner()
            .spawn_local(async move {
                let stream = DeviceStream::new(hub, target);
                let result = stream
                    .run(receiver, move |state| seen.borrow_mut().push(state.clone()))
                    .await;
                *end.borrow_mut() = Some(result);
            })
            .expect("spawn");
        harness
    }

    fn settle(&mut self) {
        self.pool.run_until_stalled();
    }

    fn advance(&mut self, ms: u64) {
        self.platform.base.advance(ms);
        self.settle();
    }

    fn last(&self) -> StreamState {
        self.states.borrow().last().cloned().expect("a state")
    }

    fn ended(&self) -> Option<StreamEnd> {
        self.end.borrow().clone()
    }
}

fn touch(phase: TouchPhase, x: f64, y: f64) -> DeviceInput {
    DeviceInput::Touch { phase, x, y }
}

fn text(frame: &Frame) -> Value {
    match frame {
        Frame::Text(text) => serde_json::from_str(text).expect("json"),
        Frame::Binary(_) => panic!("expected a text frame"),
    }
}

fn tagged(frame: &Frame) -> (u8, Value) {
    match frame {
        Frame::Binary(bytes) => (
            bytes[0],
            serde_json::from_slice(&bytes[1..]).expect("tagged json"),
        ),
        Frame::Text(_) => panic!("expected a binary frame"),
    }
}

fn screen_config(width: u32, height: u32, orientation: &str) -> Frame {
    let mut bytes = vec![0x82];
    bytes.extend(
        json!({"width": width, "height": height, "orientation": orientation})
            .to_string()
            .bytes(),
    );
    Frame::Binary(bytes)
}

#[test]
fn android_streams_screenshots_and_opens_the_input_socket_on_the_hub() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(1080, 2400)));
    h.settle();
    let state = h.last();
    assert_eq!(state.status, StreamStatus::Streaming);
    assert!(state.has_frame && state.input.connected);
    let frame = state.frame.expect("frame");
    assert_eq!(
        (frame.width, frame.height, frame.mime),
        (1080, 2400, "image/png")
    );
    let screen = state
        .screen
        .expect("android derives its screen from the frame");
    assert_eq!((screen.width, screen.height), (1080., 2400.));
    let requests = h.platform.hub.requests();
    assert_eq!(requests[0].method, "POST");
    assert!(
        requests[0]
            .url
            .contains("/vendor/serve-emu/api/screenshot?device=emulator-5554"),
        "{}",
        requests[0].url
    );
    assert_eq!(requests[0].max_response_bytes, MAX_FRAME_BYTES);
    assert!(
        h.platform.hub.socket_urls()[0]
            .contains("/vendor/serve-emu/ws?device=emulator-5554&video=0"),
        "{:?}",
        h.platform.hub.socket_urls()
    );
}

#[test]
fn a_new_screenshot_replaces_the_frame_and_an_identical_one_does_not() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.platform.hub.push_still(HubReply::Body(jpeg(100, 200)));
    h.settle();
    let first = h.last().sequence;
    assert_eq!(first, 1);
    h.advance(250);
    assert_eq!(h.last().sequence, 1, "identical bytes are not a new frame");
    h.advance(250);
    let state = h.last();
    assert_eq!(state.sequence, 2);
    assert_eq!(state.frame.expect("frame").mime, "image/jpeg");
}

#[test]
fn only_one_screenshot_request_is_ever_in_flight() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    // The hub never answers: polling must not stack requests.
    h.settle();
    h.advance(10_000);
    assert_eq!(h.platform.hub.screenshot_requests(), 1);
}

#[test]
fn a_broken_frame_ends_the_stream_and_asks_for_nothing_more() {
    for (name, body) in [
        ("truncated", {
            let mut bytes = png(10, 10);
            bytes.truncate(40);
            bytes
        }),
        ("not an image", b"<html>proxy error</html>".to_vec()),
        ("huge dimensions", png(u32::MAX, u32::MAX)),
    ] {
        let mut h = Harness::start(DevicePlatform::Android);
        h.platform.hub.push_socket(HubSocket::default());
        h.platform.hub.push_still(HubReply::Body(body));
        h.settle();
        assert_eq!(
            h.ended(),
            Some(StreamEnd::Failed(
                "The device sent a frame that could not be displayed. Reconnect to try again."
                    .into()
            )),
            "{name}"
        );
        assert!(matches!(h.last().status, StreamStatus::Failed(_)), "{name}");
        assert!(h.last().frame.is_none(), "{name}");
        h.advance(60_000);
        assert_eq!(h.platform.hub.screenshot_requests(), 1, "{name}");
    }
}

#[test]
fn an_oversized_response_ends_the_stream_without_a_frame() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform
        .hub
        .push_still(HubReply::Body(vec![0; MAX_FRAME_BYTES + 1]));
    h.settle();
    assert_eq!(
        h.ended(),
        Some(StreamEnd::Failed(
            "The device sent a frame that is too large. Reconnect to try again.".into()
        ))
    );
    assert!(h.last().frame.is_none());
}

#[test]
fn a_refused_ticket_asks_the_view_to_renew_access() {
    for status in [401, 403] {
        let mut h = Harness::start(DevicePlatform::Android);
        h.platform.hub.push_socket(HubSocket::default());
        h.platform.hub.push_still(HubReply::Status(status));
        h.settle();
        assert_eq!(h.ended(), Some(StreamEnd::Unauthorized), "{status}");
        assert_eq!(h.last().status, StreamStatus::Unauthorized);
    }
}

#[test]
fn other_errors_retry_after_a_second_with_the_stream_status_as_detail() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform.hub.push_still(HubReply::Status(503));
    h.platform.hub.push_still(HubReply::Body(png(100, 100)));
    h.settle();
    assert_eq!(h.last().status, StreamStatus::Connecting);
    assert_eq!(h.last().detail.as_deref(), Some("stream 503"));
    h.advance(999);
    assert_eq!(h.platform.hub.screenshot_requests(), 1);
    h.advance(1);
    assert_eq!(h.last().status, StreamStatus::Streaming);
    assert_eq!(h.last().detail, None);
}

#[test]
fn network_failures_never_put_the_address_or_ticket_in_a_message() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform
        .hub
        .push_still(HubReply::Fail(PlatformError::Network(
            "connect http://hub.test/api/device-hub?wsTicket=ticket-secret".into(),
        )));
    h.settle();
    for state in h.states.borrow().iter() {
        let shown = format!("{:?}", (&state.detail, &state.input.detail));
        assert!(
            !shown.contains("ticket-secret") && !shown.contains("hub.test"),
            "{shown}"
        );
    }
}

#[test]
fn no_first_frame_in_fifteen_seconds_fails_with_the_browser_message() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.settle();
    h.advance(14_999);
    assert!(h.ended().is_none());
    h.advance(1);
    assert_eq!(
        h.ended(),
        Some(StreamEnd::Failed(
            "No video received from the device. Reconnect to try again.".into()
        ))
    );
}

const STALLED: &str = "Device stream stopped receiving video. Reconnecting…";
const NO_VIDEO: &str = "No video received from the device. Reconnect to try again.";

#[test]
fn a_feed_that_stops_answering_after_a_frame_reconnects_and_keeps_the_frame() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    assert_eq!(h.last().status, StreamStatus::Streaming);
    // The next screenshot never answers.
    h.advance(250);
    h.advance(14_999);
    assert_eq!(h.last().status, StreamStatus::Streaming);
    h.advance(1);
    let state = h.last();
    assert_eq!(state.status, StreamStatus::Connecting);
    assert_eq!(state.detail.as_deref(), Some(STALLED));
    assert!(state.has_frame && state.frame.is_some());
    assert_eq!(h.platform.hub.screenshot_requests(), 2);
    h.platform.hub.push_still(HubReply::Body(jpeg(100, 200)));
    h.advance(1_000);
    assert_eq!(h.platform.hub.screenshot_requests(), 3);
    assert_eq!(h.last().status, StreamStatus::Streaming);
    assert!(h.ended().is_none());
}

#[test]
fn a_feed_that_never_recovers_fails_fifteen_seconds_after_it_dropped() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket(HubSocket::default());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    for _ in 0..40 {
        h.platform.hub.push_still(HubReply::Status(500));
    }
    h.settle();
    assert_eq!(h.last().status, StreamStatus::Streaming);
    // The hub errors from the next poll on: the stream drops to connecting at 250 ms.
    h.advance(250);
    assert_eq!(h.last().status, StreamStatus::Connecting);
    // Step the clock so each one-second retry runs when it is due.
    for _ in 0..(14_999 / 50) {
        h.advance(50);
    }
    h.advance(14_999 % 50);
    assert!(h.ended().is_none(), "{:?}", h.last());
    assert!(
        h.platform.hub.screenshot_requests() >= 15,
        "it kept retrying"
    );
    h.advance(1);
    assert_eq!(h.ended(), Some(StreamEnd::Failed(NO_VIDEO.into())));
}

#[test]
fn android_input_uses_the_serve_emu_messages() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    for input in [
        touch(TouchPhase::Begin, 0.25, 0.5),
        touch(TouchPhase::Move, 0.5, 0.5),
        touch(TouchPhase::End, 0.5, 0.75),
        DeviceInput::Button(HardwareButton::Home),
        DeviceInput::Button(HardwareButton::AppSwitcher),
        DeviceInput::Key {
            key: "Escape".into(),
            code: "Escape".into(),
            down: true,
            ctrl: false,
            meta: false,
        },
        DeviceInput::Key {
            key: "a".into(),
            code: "KeyA".into(),
            down: true,
            ctrl: false,
            meta: false,
        },
        DeviceInput::Key {
            key: "a".into(),
            code: "KeyA".into(),
            down: false,
            ctrl: false,
            meta: false,
        },
        DeviceInput::Text("hi".into()),
        // iOS-only messages are not sent to Android.
        DeviceInput::Rotate,
    ] {
        assert!(h.inputs.send(input));
    }
    h.settle();
    let sent: Vec<Value> = socket.sent().iter().map(text).collect();
    assert_eq!(
        sent,
        vec![
            json!({"type":"touch","action":"down","x":0.25,"y":0.5}),
            json!({"type":"touch","action":"move","x":0.5,"y":0.5}),
            json!({"type":"touch","action":"up","x":0.5,"y":0.75}),
            json!({"type":"home"}),
            json!({"type":"recents"}),
            json!({"type":"back"}),
            json!({"type":"text","text":"a"}),
            json!({"type":"text","text":"hi"}),
        ]
    );
}

#[test]
fn android_text_is_chunked_to_the_hub_limits() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    assert!(h.inputs.send(DeviceInput::Text("é".repeat(9_000))));
    h.settle();
    let sent = socket.sent();
    assert_eq!(sent.len(), 60);
    for frame in &sent {
        assert!(text(frame)["text"].as_str().expect("text").len() <= 300);
    }
    // More text than the input limit is dropped, not chunked and sent.
    h.inputs.send(DeviceInput::Text("x".repeat(64 * 300 + 1)));
    h.settle();
    assert_eq!(socket.sent().len(), 60);
}

#[test]
fn ios_input_waits_for_admission_and_remaps_touches_to_the_raw_framebuffer() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(1170, 2532)));
    h.settle();
    assert!(
        !h.last().input.connected,
        "no input before the hub admits it"
    );
    h.inputs.send(touch(TouchPhase::Begin, 0.1, 0.2));
    h.settle();
    assert!(
        socket.sent().is_empty(),
        "a touch before admission is dropped"
    );
    socket.push(Frame::Binary(vec![0x83]));
    socket.push(screen_config(1170, 2532, "landscape_left"));
    h.settle();
    assert!(h.last().input.connected);
    h.inputs.send(touch(TouchPhase::Begin, 0.25, 0.75));
    h.settle();
    let (tag, body) = tagged(&socket.sent()[0]);
    assert_eq!(tag, 0x03);
    assert_eq!(body, json!({"type":"begin","x":0.75,"y":0.75}));
    // The hub is asked to start capture before the socket opens, and the socket is serve-sim's.
    let requests = h.platform.hub.requests();
    assert!(requests.iter().any(|r| {
        r.url
            .contains("/vendor/serve-sim/helper/emulator-5554/stream.mjpeg")
    }));
    assert!(
        h.platform.hub.socket_urls()[0]
            .contains("/vendor/serve-sim/helper/ws?device=emulator-5554")
    );
}

#[test]
fn ios_rotates_through_the_four_orientations_and_presses_hardware_buttons() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(1170, 2532)));
    h.settle();
    socket.push(Frame::Binary(vec![0x83]));
    socket.push(screen_config(1170, 2532, "portrait"));
    h.settle();
    for input in [
        DeviceInput::Rotate,
        DeviceInput::Button(HardwareButton::Home),
        DeviceInput::Button(HardwareButton::Power),
        DeviceInput::Button(HardwareButton::Back),
        DeviceInput::Button(HardwareButton::Recents),
        DeviceInput::Key {
            key: "a".into(),
            code: "KeyA".into(),
            down: true,
            ctrl: false,
            meta: false,
        },
    ] {
        h.inputs.send(input);
    }
    h.settle();
    let sent: Vec<(u8, Value)> = socket.sent().iter().map(tagged).collect();
    assert_eq!(
        sent,
        vec![
            (0x07, json!({"orientation":"landscape_left"})),
            (0x04, json!({"button":"home"})),
            (0x04, json!({"button":"lock"})),
            // Back is an Android button; iOS has none.
            (0x04, json!({"button":"app_switcher"})),
            (0x06, json!({"type":"down","usage":4})),
        ]
    );
}

#[test]
fn input_is_dropped_while_the_socket_is_down_and_never_replayed() {
    let mut h = Harness::start(DevicePlatform::Android);
    let first = HubSocket::default();
    let second = HubSocket::default();
    h.platform.hub.push_socket(first.clone());
    h.platform.hub.push_socket(second.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    first.close(1011, "");
    h.settle();
    assert!(!h.last().input.connected);
    assert_eq!(h.last().input.detail.as_deref(), Some("closed 1011"));
    h.inputs.send(touch(TouchPhase::Begin, 0.5, 0.5));
    h.settle();
    h.advance(1_000);
    assert!(h.last().input.connected);
    assert!(second.sent().is_empty(), "{:?}", second.sent());
    h.inputs.send(touch(TouchPhase::End, 0.5, 0.5));
    h.settle();
    assert_eq!(second.sent().len(), 1);
}

#[test]
fn inputs_queued_before_the_socket_opens_are_discarded() {
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.platform
        .hub
        .push_socket_error(PlatformError::SocketHandshakeClosed {
            close: SocketClose {
                code: 1011,
                reason: String::new(),
            },
            http_status: None,
        });
    h.settle();
    h.inputs.send(touch(TouchPhase::Begin, 0.5, 0.5));
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.advance(1_000);
    assert!(h.last().input.connected);
    assert!(socket.sent().is_empty());
}

#[test]
fn the_input_queue_is_bounded_and_keeps_room_to_release() {
    let (sender, _receiver) = input_channel();
    // Offer far more than fits, so an unbounded queue fails the count instead of looping.
    let accepted = (0..10_000)
        .filter(|_| sender.send(touch(TouchPhase::Move, 0.5, 0.5)))
        .count();
    assert_eq!(accepted, 256 - 32);
    // A drag that filled the queue can still let go.
    let releases = (0..10_000)
        .filter(|_| sender.send(touch(TouchPhase::End, 0.5, 0.5)))
        .count();
    assert_eq!(releases, 32);
    assert!(!sender.send(DeviceInput::Key {
        key: "a".into(),
        code: "KeyA".into(),
        down: false,
        ctrl: false,
        meta: false,
    }));
}

#[test]
fn malformed_inputs_never_reach_the_socket() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    for input in [
        touch(TouchPhase::Begin, f64::NAN, 0.5),
        touch(TouchPhase::Move, 0.5, f64::INFINITY),
        DeviceInput::Key {
            key: "k".repeat(33),
            code: "KeyA".into(),
            down: true,
            ctrl: false,
            meta: false,
        },
    ] {
        h.inputs.send(input);
    }
    h.settle();
    assert!(socket.sent().is_empty());
}

#[test]
fn an_oversized_socket_message_closes_the_socket_and_reconnects() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let first = HubSocket::default();
    let second = HubSocket::default();
    h.platform.hub.push_socket(first.clone());
    h.platform.hub.push_socket(second.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    first.push(Frame::Binary(vec![0x82; MAX_CONTROL_BYTES + 1]));
    h.settle();
    assert!(first.closed_by_client());
    assert_eq!(
        h.last().input.detail.as_deref(),
        Some("Device input message was too large.")
    );
    assert!(h.ended().is_none());
    h.advance(1_000);
    second.push(Frame::Binary(vec![0x83]));
    h.settle();
    assert!(h.last().input.connected);
}

#[test]
fn a_rejected_upgrade_or_expired_ticket_asks_for_new_access() {
    let refused = |http_status| PlatformError::SocketHandshakeClosed {
        close: SocketClose {
            code: 1006,
            reason: String::new(),
        },
        http_status,
    };
    for status in [401, 403] {
        let mut h = Harness::start(DevicePlatform::Android);
        h.platform.hub.push_socket_error(refused(Some(status)));
        h.platform.hub.push_still(HubReply::Hang);
        h.settle();
        assert_eq!(h.ended(), Some(StreamEnd::InputRefused), "{status}");
        assert_eq!(h.last().status, StreamStatus::Unauthorized);
    }
    // A browser cannot see why an upgrade failed. The screenshot carries the same ticket and
    // says so by its status.
    let mut h = Harness::start(DevicePlatform::Android);
    h.platform.hub.push_socket_error(refused(None));
    h.platform.hub.push_still(HubReply::Status(401));
    h.settle();
    assert_eq!(h.ended(), Some(StreamEnd::Unauthorized));
}

#[test]
fn an_abnormal_input_close_under_a_ticket_reconnects_only_the_input() {
    for platform in [DevicePlatform::Android, DevicePlatform::Ios] {
        let mut h = Harness::start(platform.clone());
        let (first, second) = (HubSocket::default(), HubSocket::default());
        h.platform.hub.push_socket(first.clone());
        h.platform.hub.push_socket(second.clone());
        for _ in 0..8 {
            h.platform.hub.push_still(HubReply::Body(png(100, 200)));
        }
        h.settle();
        first.close(1006, "");
        h.settle();
        let state = h.last();
        assert_eq!(state.status, StreamStatus::Streaming, "{platform:?}");
        assert!(!state.input.connected);
        assert_eq!(state.input.detail.as_deref(), Some("input socket refused"));
        assert!(h.ended().is_none(), "{platform:?}");
        h.advance(1_000);
        if platform == DevicePlatform::Ios {
            second.push(Frame::Binary(vec![0x83]));
            h.settle();
        }
        assert!(h.last().input.connected, "{platform:?}");
        assert_eq!(h.platform.hub.socket_urls().len(), 2);
    }
}

#[test]
fn a_closed_input_socket_that_names_a_refusal_asks_for_new_access() {
    for code in [1008, 4401] {
        let mut h = Harness::start(DevicePlatform::Android);
        let socket = HubSocket::default();
        h.platform.hub.push_socket(socket.clone());
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
        h.settle();
        socket.close(code, "");
        h.settle();
        assert_eq!(h.ended(), Some(StreamEnd::InputRefused), "{code}");
    }
}

#[test]
fn a_lease_that_ended_fails_the_stream_with_the_reason() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    socket.close(4001, "idle timeout");
    h.settle();
    assert_eq!(
        h.ended(),
        Some(StreamEnd::Failed("Device lease ended: idle timeout".into()))
    );
}

#[test]
fn dropping_every_input_sender_stops_the_stream_and_closes_the_socket() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    drop(std::mem::replace(&mut h.inputs, input_channel().0));
    h.settle();
    assert_eq!(h.ended(), Some(StreamEnd::Stopped));
    assert!(socket.closed_by_client());
}

fn duo_screen() -> Frame {
    let mut bytes = vec![0x82];
    bytes.extend(
        json!({"width": 1000, "height": 2000, "orientation": "portrait", "screenId": 1,
               "supportsHingeAngle": true, "hingeAngle": 0})
        .to_string()
        .bytes(),
    );
    Frame::Binary(bytes)
}

fn duo_ready(h: &mut Harness) -> HubSocket {
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    socket.push(Frame::Binary(vec![0x83]));
    socket.push(duo_screen());
    h.settle();
    socket
}

#[test]
fn duo_controls_travel_with_a_request_id_and_wait_for_the_reply() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = duo_ready(&mut h);
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(90.)));
    h.settle();
    let (tag, body) = tagged(&socket.sent()[0]);
    assert_eq!(tag, 0x10);
    assert_eq!(
        body,
        json!({"requestId":1,"command":{"control":"angle","value":90.0}})
    );
    assert!(h.last().duo.pending);
    // A second command waits behind the first; only the newest queued one survives.
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(45.)));
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(10.)));
    h.settle();
    assert_eq!(socket.sent().len(), 1);
    let mut reply = vec![0x90];
    reply.extend(json!({"requestId":1,"ok":true}).to_string().bytes());
    socket.push(Frame::Binary(reply));
    h.settle();
    let (_, next) = tagged(&socket.sent()[1]);
    assert_eq!(next["command"]["value"], json!(10.0));
    assert_eq!(next["requestId"], json!(2));
}

#[test]
fn a_failed_or_silent_duo_control_reports_an_unknown_position() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = duo_ready(&mut h);
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(90.)));
    h.settle();
    h.advance(4_999);
    assert!(h.last().duo.pending);
    h.advance(1);
    assert_eq!(
        h.last().duo.error.as_deref(),
        Some("Device control timed out. Its position is unknown.")
    );
    assert!(!h.last().duo.pending);
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(30.)));
    h.settle();
    let mut reply = vec![0x90];
    reply.extend(
        json!({"requestId":2,"ok":false,"error":"nope"})
            .to_string()
            .bytes(),
    );
    socket.push(Frame::Binary(reply));
    h.settle();
    assert_eq!(h.last().duo.error.as_deref(), Some("nope"));
}

#[test]
fn duo_controls_need_a_screen_that_supports_them() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    socket.push(Frame::Binary(vec![0x83]));
    socket.push(screen_config(1000, 2000, "portrait"));
    h.settle();
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(90.)));
    h.settle();
    assert!(socket.sent().is_empty());
    assert_eq!(
        h.last().duo.error.as_deref(),
        Some("Device is disconnected.")
    );
    // Out-of-range angles never queue.
    h.inputs.send(DeviceInput::Duo(DuoCommand::Angle(181.)));
    h.settle();
    assert!(!h.last().duo.pending);
}

#[test]
fn orientation_through_duo_resolves_when_the_screen_config_arrives() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = duo_ready(&mut h);
    h.inputs.send(DeviceInput::Rotate);
    h.settle();
    let (tag, body) = tagged(&socket.sent()[0]);
    assert_eq!((tag, body), (0x07, json!({"orientation":"landscape_left"})));
    assert!(h.last().duo.pending);
    socket.push(screen_config(2000, 1000, "landscape_left"));
    h.settle();
    assert!(!h.last().duo.pending);
}

fn lcg(state: &mut u64) -> u8 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (*state >> 33) as u8
}

#[test]
fn hostile_socket_messages_never_panic_grow_state_or_end_the_stream() {
    let mut h = Harness::start(DevicePlatform::Ios);
    let socket = duo_ready(&mut h);
    let mut state = 7_u64;
    let valid_config = {
        let Frame::Binary(bytes) = duo_screen() else {
            unreachable!()
        };
        bytes
    };
    // Random messages, every prefix of a valid config, and absurd declared values.
    for _ in 0..300 {
        let length = usize::from(lcg(&mut state)) % 200;
        let mut bytes: Vec<u8> = (0..length).map(|_| lcg(&mut state)).collect();
        if let Some(first) = bytes.first_mut() {
            *first = [0x82, 0x83, 0x90, 0x00][usize::from(*first) % 4];
        }
        socket.push(Frame::Binary(bytes));
    }
    for end in 0..valid_config.len() {
        socket.push(Frame::Binary(valid_config[..end].to_vec()));
    }
    for hostile in [
        json!({"width": 1e308, "height": 1e308, "orientation": "portrait"}),
        json!({"width": -1, "height": 5, "orientation": "portrait"}),
        json!({"width": 1, "height": 1, "orientation": "sideways"}),
        json!({"width": 1, "height": 1, "orientation": "portrait", "hingeAngle": 1e9}),
        json!({"requestId": u64::MAX, "ok": true}),
    ] {
        for tag in [0x82, 0x90] {
            let mut bytes = vec![tag];
            bytes.extend(hostile.to_string().bytes());
            socket.push(Frame::Binary(bytes));
        }
    }
    h.settle();
    assert!(h.ended().is_none());
    assert!(!socket.closed_by_client());
    // Whatever arrived, the held state is one screen, one frame and no queue.
    let state = h.last();
    assert!(state.screen.is_some());
    assert!(state.frame.is_some());
}

#[test]
fn text_messages_from_the_hub_are_bounded_and_otherwise_ignored() {
    let mut h = Harness::start(DevicePlatform::Android);
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    socket.push(Frame::Text(r#"{"type":"video-session"}"#.into()));
    h.settle();
    assert!(h.last().input.connected);
    assert!(!socket.closed_by_client());
    socket.push(Frame::Text("x".repeat(MAX_CONTROL_BYTES + 1)));
    h.settle();
    assert!(socket.closed_by_client());
}

#[test]
fn a_watch_only_stream_never_opens_the_input_socket() {
    let mut watch = target(DevicePlatform::Android);
    watch.video_only = true;
    let mut h = Harness::start_with(watch, HubPlatform::default());
    h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    h.settle();
    assert_eq!(h.last().status, StreamStatus::Streaming);
    assert!(!h.last().input.connected);
    h.inputs.send(touch(TouchPhase::Begin, 0.5, 0.5));
    h.settle();
    assert!(h.platform.hub.socket_urls().is_empty());
    assert!(h.ended().is_none());
}

struct DecodeFailureFixture {
    pool: LocalPool,
    decode_failure: DecodeFailure,
    end: Rc<RefCell<Option<StreamEnd>>>,
    states: Rc<RefCell<Vec<StreamState>>>,
    _inputs: InputSender,
}

fn spawn_decode_failure_stream(
    platform: &HubPlatform,
    target: DeviceTarget,
) -> DecodeFailureFixture {
    let pool = LocalPool::new();
    let states = Rc::new(RefCell::new(Vec::new()));
    let end = Rc::new(RefCell::new(None));
    let (inputs, receiver) = input_channel();
    let stream = DeviceStream::new(platform.clone(), target);
    let decode_failure = stream.decode_failure();
    let seen = states.clone();
    let end_out = end.clone();
    pool.spawner()
        .spawn_local(async move {
            let result = stream
                .run(receiver, move |state| seen.borrow_mut().push(state.clone()))
                .await;
            *end_out.borrow_mut() = Some(result);
        })
        .expect("spawn");
    DecodeFailureFixture {
        pool,
        decode_failure,
        end,
        states,
        _inputs: inputs,
    }
}

#[test]
fn a_decode_failure_closes_the_socket_and_ends_the_stream() {
    let platform = HubPlatform::default();
    let socket = HubSocket::default();
    platform.hub.push_socket(socket.clone());
    platform.hub.push_still(HubReply::Body(png(100, 200)));
    let mut fx = spawn_decode_failure_stream(&platform, target(DevicePlatform::Android));
    fx.pool.run_until_stalled();
    assert_eq!(
        fx.states.borrow().last().expect("state").status,
        StreamStatus::Streaming
    );
    fx.decode_failure.fail();
    fx.pool.run_until_stalled();
    assert!(socket.closed_by_client());
    assert_eq!(
        *fx.end.borrow(),
        Some(StreamEnd::Failed(
            "Could not display the device stream. Reconnect to try again.".into()
        ))
    );
    assert!(matches!(
        fx.states.borrow().last().expect("final state").status,
        StreamStatus::Failed(_)
    ));
    platform.base.advance(1_000);
    fx.pool.run_until_stalled();
    assert_eq!(platform.hub.screenshot_requests(), 1);
}

#[test]
fn a_decode_failure_ends_a_watch_only_stream() {
    let mut watch = target(DevicePlatform::Android);
    watch.video_only = true;
    let platform = HubPlatform::default();
    for _ in 0..5 {
        platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    let mut fx = spawn_decode_failure_stream(&platform, watch);
    fx.pool.run_until_stalled();
    assert_eq!(
        fx.states.borrow().last().expect("state").status,
        StreamStatus::Streaming
    );
    let shots_before = platform.hub.screenshot_requests();
    assert_eq!(shots_before, 1);
    assert!(platform.hub.socket_urls().is_empty());
    fx.decode_failure.fail();
    fx.pool.run_until_stalled();
    assert_eq!(
        *fx.end.borrow(),
        Some(StreamEnd::Failed(
            "Could not display the device stream. Reconnect to try again.".into()
        ))
    );
    platform.base.advance(2_000);
    fx.pool.run_until_stalled();
    assert_eq!(platform.hub.screenshot_requests(), shots_before);
}

/// R2-8. The Android input socket (`video=0`) carries no picture. TypeScript's `connectAndroid(true)`
/// only reports input as disconnected when it fails and leaves the video state alone, so a hub
/// whose input socket keeps failing still streams at the polling rate.
#[test]
fn a_failing_input_socket_leaves_the_picture_streaming() {
    let mut h = Harness::start(DevicePlatform::Android);
    // No socket is scripted: every attempt fails before it opens.
    for _ in 0..40 {
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    h.settle();
    assert_eq!(h.last().status, StreamStatus::Streaming);
    let before = h.platform.hub.screenshot_requests();
    for _ in 0..20 {
        h.advance(250);
    }
    let state = h.last();
    assert_eq!(state.status, StreamStatus::Streaming, "{:?}", state.detail);
    assert!(!state.input.connected);
    assert_eq!(state.input.detail.as_deref(), Some("input socket refused"));
    assert!(h.ended().is_none());
    assert!(
        h.states
            .borrow()
            .iter()
            .skip_while(|state| state.status != StreamStatus::Streaming)
            .all(|state| state.status == StreamStatus::Streaming),
        "the picture went back to connecting"
    );
    // One screenshot every 250 ms between requests, as with a working socket.
    assert_eq!(h.platform.hub.screenshot_requests() - before, 20);
    // Attempts at 0 s, 1 s and 3 s; the next waits four seconds more.
    assert_eq!(
        h.platform.hub.socket_urls().len(),
        3,
        "the input socket is retried, backing off"
    );
}

/// The times, from the first, of the input socket attempts made while the fake clock runs `ms`
/// one millisecond at a time.
fn attempt_times(h: &mut Harness, ms: u64) -> Vec<u64> {
    let start = h.platform.base.monotonic_ms();
    let mut seen = h.platform.hub.socket_urls().len();
    let mut times = Vec::new();
    for _ in 0..ms {
        h.advance(1);
        let now = h.platform.hub.socket_urls().len();
        for _ in seen..now {
            times.push(h.platform.base.monotonic_ms() - start);
        }
        seen = now;
    }
    times
}

fn gaps(times: &[u64]) -> Vec<u64> {
    times.windows(2).map(|pair| pair[1] - pair[0]).collect()
}

/// Each gap is its nominal delay less at most a fifth, the jitter.
fn assert_backs_off(gaps: &[u64], nominal: &[u64]) {
    assert_eq!(gaps.len(), nominal.len(), "{gaps:?}");
    for (gap, nominal) in gaps.iter().zip(nominal) {
        assert!(
            (nominal - nominal / 5..=*nominal).contains(gap),
            "gaps {gaps:?}, nominal {nominal}"
        );
    }
}

#[test]
fn the_input_backoff_doubles_to_its_cap_and_jitter_only_shortens_it() {
    for random in [0, 1, 128, 255] {
        let mut backoff = InputBackoff::default();
        let delays: Vec<_> = (0..7).map(|_| backoff.next(random)).collect();
        let nominal = [1_000, 2_000, 4_000, 8_000, 8_000, 8_000, 8_000];
        assert_backs_off(&delays, &nominal);
        if random == 0 {
            assert_eq!(delays, nominal);
        }
        backoff.reset();
        assert_eq!(backoff.next(0), RETRY_DELAY_MS);
    }
    // Many failures neither overflow nor pass the cap.
    let mut backoff = InputBackoff {
        failures: u32::MAX - 1,
    };
    assert_eq!(backoff.next(0), INPUT_RETRY_MAX_MS);
    assert_eq!(backoff.next(0), INPUT_RETRY_MAX_MS);
}

/// The fake clock runs a millisecond at a time: the input socket that keeps failing is tried at
/// 1, 2, 4 and then 8 seconds apart while the picture streams on.
#[test]
fn a_failing_input_socket_is_retried_with_a_growing_delay() {
    let mut h = Harness::start(DevicePlatform::Android);
    for _ in 0..200 {
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    h.settle();
    // The first attempt was made at the start; the six after it all fall within 31 seconds.
    let mut times = vec![0];
    times.extend(attempt_times(&mut h, 31_000));
    assert_backs_off(&gaps(&times), &[1_000, 2_000, 4_000, 8_000, 8_000, 8_000]);
    assert_eq!(h.last().status, StreamStatus::Streaming);
    assert!(h.ended().is_none());
}

/// A socket that stays up starts the delays over; one the hub drops at once does not.
#[test]
fn only_a_lasting_input_connection_resets_the_backoff() {
    let mut h = Harness::start(DevicePlatform::Android);
    for _ in 0..400 {
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    h.settle();
    // Three failures (at the start, then after one and two seconds): the next wait is four.
    let times = attempt_times(&mut h, 3_500);
    assert_eq!(times.len(), 2);
    // The fourth attempt opens, and the hub drops it at once: the waits go on growing.
    let brief = HubSocket::default();
    h.platform.hub.push_socket(brief.clone());
    let times = attempt_times(&mut h, 4_000);
    assert_eq!(times.len(), 1);
    assert!(h.last().input.connected);
    brief.close(1006, "");
    h.settle();
    let times = attempt_times(&mut h, 8_100);
    assert_eq!(
        times.len(),
        1,
        "the wait after a brief socket is eight seconds"
    );
    assert!(
        (6_400..=8_000).contains(&times[0]),
        "{times:?}: a socket dropped at once is not a successful connection"
    );
    // This one stays up past the stable time, then drops: the next wait is one second again.
    let lasting = HubSocket::default();
    h.platform.hub.push_socket(lasting.clone());
    let times = attempt_times(&mut h, 8_100);
    assert_eq!(times.len(), 1);
    h.advance(INPUT_STABLE_MS);
    assert!(h.last().input.connected);
    lasting.close(1006, "");
    h.settle();
    let times = attempt_times(&mut h, 1_100);
    assert_eq!(times.len(), 1, "{times:?}");
    assert!((800..=1_000).contains(&times[0]), "{times:?}");
}

/// Opens the next input socket of a fresh stream on `platform` and, for iOS, admits it. The hub
/// keeps the picture coming.
fn open_input(platform: DevicePlatform) -> (Harness, HubSocket) {
    let mut h = Harness::start(platform.clone());
    let socket = HubSocket::default();
    h.platform.hub.push_socket(socket.clone());
    for _ in 0..200 {
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    h.settle();
    if platform == DevicePlatform::Ios {
        socket.push(Frame::Binary(vec![0x83]));
        h.settle();
    }
    assert!(h.last().input.connected, "{platform:?}");
    (h, socket)
}

const REFUSALS: [(DevicePlatform, u16); 4] = [
    (DevicePlatform::Android, 1008),
    (DevicePlatform::Android, 4401),
    (DevicePlatform::Ios, 1008),
    (DevicePlatform::Ios, 4401),
];

/// A hub that refuses input by closing the socket it just let open (Android, or iOS after
/// admission) has connected for a moment, but never reports a socket that lasted: the mirror
/// counts that refusal against its bound.
#[test]
fn an_input_socket_closed_with_a_refusal_soon_after_opening_never_lasted() {
    for (platform, code) in REFUSALS {
        for open_for in [0, INPUT_STABLE_MS - 1] {
            let (mut h, socket) = open_input(platform.clone());
            h.advance(open_for);
            socket.close(code, "operate missing");
            h.settle();
            assert_eq!(
                h.ended(),
                Some(StreamEnd::InputRefused),
                "{platform:?} {code} after {open_for} ms"
            );
            assert!(
                h.states.borrow().iter().all(|state| !state.input.lasted),
                "{platform:?} {code} after {open_for} ms: a refused socket counted as lasting"
            );
        }
    }
}

/// A socket that stays up for the stable time reports so while it is open, and a refusal after
/// it still ends the run as a refusal.
#[test]
fn an_input_socket_refused_after_it_lasted_reports_that_it_lasted() {
    for (platform, code) in REFUSALS {
        let (mut h, socket) = open_input(platform.clone());
        h.advance(INPUT_STABLE_MS - 1);
        assert!(!h.last().input.lasted, "{platform:?} {code}");
        h.advance(1_001);
        assert!(h.last().input.lasted, "{platform:?} {code}: still open");
        socket.close(code, "ticket expired");
        h.settle();
        assert_eq!(
            h.ended(),
            Some(StreamEnd::InputRefused),
            "{platform:?} {code}"
        );
        assert!(
            h.last().input.lasted,
            "{platform:?} {code}: after the refusal"
        );
    }
}

/// Runs the fake clock a millisecond at a time until the next input socket attempt, at most
/// `ms`, and returns how long that took.
fn next_attempt(h: &mut Harness, ms: u64) -> u64 {
    let start = h.platform.base.monotonic_ms();
    let seen = h.platform.hub.socket_urls().len();
    for _ in 0..ms {
        h.advance(1);
        if h.platform.hub.socket_urls().len() > seen {
            return h.platform.base.monotonic_ms() - start;
        }
    }
    panic!("no input socket attempt within {ms} ms");
}

/// iOS input counts only once the helper admits the socket: an open socket it never admits does
/// not start the delays over however long it stays, and neither does an admitted one dropped
/// just short of the stable time. One admitted for the stable time does.
#[test]
fn ios_backoff_resets_only_after_an_admitted_socket_lasts() {
    let mut h = Harness::start(DevicePlatform::Ios);
    for _ in 0..400 {
        h.platform.hub.push_still(HubReply::Body(png(100, 200)));
    }
    h.settle();
    // Attempts at 0 and 1 s fail; the next waits two seconds.
    let wait = next_attempt(&mut h, 1_100);
    assert!((800..=1_000).contains(&wait), "{wait}");
    let unadmitted = HubSocket::default();
    h.platform.hub.push_socket(unadmitted.clone());
    let wait = next_attempt(&mut h, 2_100);
    assert!((1_600..=2_000).contains(&wait), "{wait}");
    h.advance(INPUT_STABLE_MS + 1_000);
    assert!(!h.last().input.connected && !h.last().input.lasted);
    unadmitted.close(1006, "");
    h.settle();
    let short = HubSocket::default();
    h.platform.hub.push_socket(short.clone());
    let wait = next_attempt(&mut h, 4_100);
    assert!(
        (3_200..=4_000).contains(&wait),
        "{wait}: a socket never admitted started the delays over"
    );
    short.push(Frame::Binary(vec![0x83]));
    h.settle();
    assert!(h.last().input.connected);
    h.advance(INPUT_STABLE_MS - 1);
    short.close(1006, "");
    h.settle();
    let stable = HubSocket::default();
    h.platform.hub.push_socket(stable.clone());
    let wait = next_attempt(&mut h, 8_100);
    assert!(
        (6_400..=8_000).contains(&wait),
        "{wait}: a socket admitted for less than the stable time started the delays over"
    );
    assert!(h.states.borrow().iter().all(|state| !state.input.lasted));
    stable.push(Frame::Binary(vec![0x83]));
    h.settle();
    h.advance(INPUT_STABLE_MS);
    assert!(h.last().input.lasted);
    stable.close(1006, "");
    h.settle();
    let wait = next_attempt(&mut h, 1_100);
    assert!((800..=1_000).contains(&wait), "{wait}");
}
