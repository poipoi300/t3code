use super::*;
use crate::{
    device_stream::frame::tests::{jpeg, png},
    testing::device_hub::{HubPlatform, HubReply},
};
use futures::executor::block_on;
use serde_json::json;

fn target() -> DeviceTarget {
    DeviceTarget {
        platform: t3_contracts::device::DevicePlatform::Android,
        device_id: "emulator 5554".into(),
        access: DeviceHubAccess {
            http_base: "http://hub.test/api/device-hub".into(),
            ws_base: "ws://hub.test/api/device-hub".into(),
            query: [("wsTicket".to_owned(), "secret".to_owned())].into(),
            credentials: false,
        },
        prefer_mjpeg: false,
        panel_id: None,
        video_only: false,
        serve_sim_only: false,
    }
}

#[test]
fn a_screenshot_is_a_checked_image_posted_to_the_hub() {
    let platform = HubPlatform::default();
    platform.hub.push_still(HubReply::Body(png(100, 200)));
    let bytes = block_on(capture_screenshot(&platform, &target())).expect("screenshot");
    assert_eq!(bytes, png(100, 200));
    let request = &platform.hub.requests()[0];
    assert_eq!(request.method, "POST");
    assert!(
        request
            .url
            .contains("/vendor/serve-emu/api/screenshot?device=emulator%205554")
    );
    assert_eq!(request.max_response_bytes, MAX_FRAME_BYTES);
    let platform = HubPlatform::default();
    platform.hub.push_still(HubReply::Body(jpeg(10, 10)));
    assert!(block_on(capture_screenshot(&platform, &target())).is_ok());
}

#[test]
fn screenshot_failures_use_the_browser_messages() {
    for (reply, status, message) in [
        (
            HubReply::Status(500),
            Some(500),
            "Screenshot capture failed (500). Try again.",
        ),
        (
            HubReply::Status(401),
            Some(401),
            "Screenshot capture failed (401). Try again.",
        ),
        (
            HubReply::Fail(PlatformError::Network("x".into())),
            None,
            "Screenshot capture failed. Try again.",
        ),
        (
            HubReply::Body(Vec::new()),
            None,
            "The device returned an empty screenshot. Try again.",
        ),
        (
            HubReply::Body(b"nope".to_vec()),
            None,
            "The device returned an invalid screenshot. Try again.",
        ),
        (
            HubReply::Body(vec![0; MAX_FRAME_BYTES + 1]),
            None,
            "The device returned an oversized screenshot. Try again.",
        ),
    ] {
        let platform = HubPlatform::default();
        platform.hub.push_still(reply);
        let error = block_on(capture_screenshot(&platform, &target())).expect_err("failure");
        assert_eq!((error.status, error.message.as_str()), (status, message));
    }
}

#[test]
fn fold_answers_are_validated_field_by_field() {
    let good =
        json!({"ok":true,"fold":{"supported":true,"posture":"half_opened","hingeAngle":90.5}});
    let fold = parse_fold(&good).expect("fold");
    assert_eq!(fold.posture, Some(FoldReport::HalfOpened));
    assert_eq!(fold.angle(), 90.5);
    let closed = parse_fold(
        &json!({"ok":true,"fold":{"supported":true,"posture":"closed","hingeAngle":null}}),
    )
    .expect("closed");
    assert_eq!(closed.angle(), 0.);
    let unknown =
        parse_fold(&json!({"ok":true,"fold":{"supported":false,"posture":null,"hingeAngle":null}}))
            .expect("unsupported");
    assert_eq!(unknown.angle(), 180.);
    for bad in [
        json!(null),
        json!({"ok":false,"fold":{}}),
        json!({"ok":true}),
        json!({"ok":true,"fold":{"supported":"yes","posture":null,"hingeAngle":null}}),
        json!({"ok":true,"fold":{"supported":true,"posture":"sideways","hingeAngle":null}}),
        json!({"ok":true,"fold":{"supported":true,"posture":null,"hingeAngle":"90"}}),
        json!({"ok":true,"fold":{"supported":true,"posture":null}}),
    ] {
        assert_eq!(
            parse_fold(&bad).expect_err("bad").message,
            "Unexpected Android fold response.",
            "{bad}"
        );
    }
}

fn fold_json(posture: &str, angle: f64) -> Vec<u8> {
    json!({"ok":true,"fold":{"supported":true,"posture":posture,"hingeAngle":angle}})
        .to_string()
        .into_bytes()
}

#[test]
fn reading_and_setting_the_fold_use_get_and_post_on_the_fold_endpoint() {
    let platform = HubPlatform::default();
    let access = target().access;
    platform
        .hub
        .push_still(HubReply::Body(fold_json("opened", 180.)));
    let fold = block_on(read_android_fold(&platform, &access, "emulator 5554")).expect("read");
    assert_eq!(fold.angle(), 180.);
    platform
        .hub
        .push_still(HubReply::Body(fold_json("closed", 0.)));
    let fold = block_on(set_android_fold(
        &platform,
        &access,
        "emulator 5554",
        FoldPosture::Closed,
    ))
    .expect("set");
    assert_eq!(fold.posture, Some(FoldReport::Closed));
    let requests = platform.hub.requests();
    assert_eq!(requests[0].method, "GET");
    assert!(requests[0].body.is_empty());
    assert!(
        requests[0]
            .url
            .contains("/vendor/serve-emu/api/fold?device=emulator+5554&wsTicket=secret")
    );
    assert_eq!(requests[1].method, "POST");
    assert_eq!(requests[1].body, br#"{"posture":"closed"}"#);
}

#[test]
fn fold_failures_carry_the_hub_message_or_the_status() {
    let platform = HubPlatform::default();
    let access = target().access;
    platform.hub.push_still(HubReply::Response(
        409,
        br#"{"error":"Emulator is busy."}"#.to_vec(),
    ));
    let error = block_on(set_android_fold(
        &platform,
        &access,
        "a",
        FoldPosture::Opened,
    ))
    .expect_err("busy");
    assert_eq!(
        (error.status, error.message.as_str()),
        (Some(409), "Emulator is busy.")
    );
    platform
        .hub
        .push_still(HubReply::Response(502, b"<html>".to_vec()));
    let error = block_on(read_android_fold(&platform, &access, "a")).expect_err("bad gateway");
    assert_eq!(error.message, "Fold command failed (502).");
    platform.hub.push_still(HubReply::Response(401, Vec::new()));
    assert!(
        block_on(read_android_fold(&platform, &access, "a"))
            .expect_err("expired")
            .unauthorized()
    );
    platform.hub.push_still(HubReply::Body(b"{}".to_vec()));
    let error = block_on(read_android_fold(&platform, &access, "a")).expect_err("unexpected");
    assert_eq!(error.message, "Unexpected Android fold response.");
}

#[test]
fn a_fold_command_that_never_answers_times_out() {
    use futures::{executor::LocalPool, task::LocalSpawnExt};
    let platform = HubPlatform::default();
    platform.hub.push_still(HubReply::Hang);
    let mut pool = LocalPool::new();
    let result = std::rc::Rc::new(std::cell::RefCell::new(None));
    let seen = result.clone();
    let p = platform.clone();
    let access = target().access;
    pool.spawner()
        .spawn_local(async move {
            *seen.borrow_mut() =
                Some(set_android_fold(&p, &access, "a", FoldPosture::Closed).await);
        })
        .expect("spawn");
    pool.run_until_stalled();
    platform.base.advance(FOLD_TIMEOUT_MS - 1);
    pool.run_until_stalled();
    assert!(result.borrow().is_none());
    platform.base.advance(1);
    pool.run_until_stalled();
    assert_eq!(
        result
            .borrow()
            .as_ref()
            .expect("done")
            .as_ref()
            .expect_err("timeout")
            .message,
        "Fold command timed out."
    );
}
