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

fn ios_target() -> DeviceTarget {
    DeviceTarget {
        platform: t3_contracts::device::DevicePlatform::Ios,
        ..target()
    }
}

fn ax(platform: &HubPlatform, target: &DeviceTarget) -> AxTree {
    block_on(fetch_ax_tree(platform, target)).expect("ax tree")
}

#[test]
fn the_android_tree_is_read_and_normalized_as_the_browser_does() {
    let platform = HubPlatform::default();
    let node = |id: u32, bounds: [f64; 4], extra: serde_json::Value| {
        let mut node = json!({"id": id, "bounds": {
            "left": bounds[0], "top": bounds[1], "right": bounds[2], "bottom": bounds[3]}});
        node.as_object_mut()
            .expect("object")
            .extend(extra.as_object().expect("object").clone());
        node
    };
    let payload = json!({"nodes": [
        node(0, [0., 0., 1000., 2000.], json!({})),
        node(5, [100., 200., 300., 400.],
            json!({"text": "OK", "className": "android.widget.Button"})),
        node(6, [0., 0., 1000., 1900.], json!({"text": "Covers the screen"})),
        node(7, [10., 10., 20., 20.], json!({})),
        node(8, [10., 10., 20., 20.], json!({"clickable": true})),
        node(9, [0., 0., 10., 10.], json!({"contentDescription": "Menu"})),
        {"id": 10, "text": "No bounds"},
    ]});
    platform
        .hub
        .push_still(HubReply::Body(payload.to_string().into_bytes()));
    let tree = ax(&platform, &target());
    assert!(tree.errors.is_empty());
    let ids: Vec<_> = tree.elements.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(ids, ["5", "8", "9"]);
    let ok = &tree.elements[0];
    assert_eq!((ok.label.as_str(), ok.role.as_str()), ("OK", "Button"));
    assert_eq!((ok.x, ok.y, ok.width, ok.height), (0.1, 0.1, 0.2, 0.1));
    assert_eq!(tree.elements[2].label, "Menu");
    let request = &platform.hub.requests()[0];
    assert_eq!(request.method, "GET");
    assert!(
        request
            .url
            .ends_with("/vendor/serve-emu/api/accessibility?device=emulator+5554&wsTicket=secret"),
        "{}",
        request.url
    );
    assert_eq!(request.max_response_bytes, MAX_AX_RESPONSE_BYTES);
}

#[test]
fn the_ios_tree_is_flattened_with_paths_for_ids() {
    let platform = HubPlatform::default();
    let payload = json!([{
        "frame": {"x": 0, "y": 0, "width": 400, "height": 800},
        "type": "Application",
        "children": [
            {"AXUniqueId": "login", "AXLabel": "Log in", "type": "Button",
             "frame": {"x": 40, "y": 80, "width": 200, "height": 40}},
            {"type": "Image", "frame": {"x": 0, "y": 0, "width": 40, "height": 40},
             "children": [{"frame": {"x": 0, "y": 0, "width": 0, "height": 10}}]},
        ]
    }]);
    platform
        .hub
        .push_still(HubReply::Body(payload.to_string().into_bytes()));
    let tree = ax(&platform, &ios_target());
    let summary: Vec<_> = tree
        .elements
        .iter()
        .map(|e| (e.id.as_str(), e.label.as_str(), e.role.as_str()))
        .collect();
    assert_eq!(
        summary,
        [("login", "Log in", "Button"), ("0.1", "", "Image")]
    );
    assert_eq!(
        (
            tree.elements[0].x,
            tree.elements[0].y,
            tree.elements[0].width
        ),
        (0.1, 0.1, 0.5)
    );
    assert!(
        platform.hub.requests()[0]
            .url
            .contains("/vendor/serve-sim/helper/emulator%205554/ax?wsTicket=secret")
    );
}

#[test]
fn an_unexpected_payload_is_reported_not_drawn() {
    for (target, body, error) in [
        (
            target(),
            json!({"error": "uiautomator busy"}),
            "uiautomator busy",
        ),
        (
            target(),
            json!({"nodes": 3}),
            "Unexpected accessibility payload.",
        ),
        (ios_target(), json!({"error": "no helper"}), "no helper"),
        (
            ios_target(),
            json!("text"),
            "Unexpected accessibility payload.",
        ),
    ] {
        let platform = HubPlatform::default();
        platform
            .hub
            .push_still(HubReply::Body(body.to_string().into_bytes()));
        let tree = ax(&platform, &target);
        assert!(tree.elements.is_empty());
        assert_eq!(tree.errors, [error]);
    }
    let platform = HubPlatform::default();
    platform
        .hub
        .push_still(HubReply::Body(b"not json".to_vec()));
    assert!(block_on(fetch_ax_tree(&platform, &target())).is_err());
    let platform = HubPlatform::default();
    platform.hub.push_still(HubReply::Status(401));
    let error = block_on(fetch_ax_tree(&platform, &target())).expect_err("refused");
    assert!(error.unauthorized());
}

#[test]
fn a_hostile_tree_is_capped_in_elements_and_label_length() {
    let platform = HubPlatform::default();
    let mut nodes = vec![json!({"bounds": {"left": 0, "top": 0, "right": 100, "bottom": 100}})];
    for index in 0..5_000 {
        nodes.push(json!({"id": index, "text": "x".repeat(10_000),
            "bounds": {"left": 1, "top": 1, "right": 2, "bottom": 2}}));
    }
    let body = json!({ "nodes": nodes }).to_string().into_bytes();
    assert!(body.len() < MAX_AX_RESPONSE_BYTES * 16);
    platform.hub.push_still(HubReply::Body(body));
    // The body is far past the response cap: the hub request fails, nothing is parsed.
    assert!(block_on(fetch_ax_tree(&platform, &target())).is_err());

    let platform = HubPlatform::default();
    let mut nodes = vec![json!({"bounds": {"left": 0, "top": 0, "right": 100, "bottom": 100}})];
    for index in 0..2_000 {
        nodes.push(json!({"id": index, "text": "y".repeat(600),
            "bounds": {"left": 1, "top": 1, "right": 2, "bottom": 2}}));
    }
    platform.hub.push_still(HubReply::Body(
        json!({ "nodes": nodes }).to_string().into_bytes(),
    ));
    let tree = ax(&platform, &target());
    assert_eq!(tree.elements.len(), AX_ELEMENT_LIMIT);
    assert!(
        tree.elements
            .iter()
            .all(|e| e.label.chars().count() == MAX_AX_LABEL_CHARS)
    );
}

#[test]
fn a_hostile_ios_tree_is_capped_in_elements() {
    let platform = HubPlatform::default();
    let children: Vec<_> = (0..2_000)
        .map(|index| {
            json!({"AXUniqueId": format!("e{index}"), "AXLabel": "z".repeat(600),
            "frame": {"x": 1, "y": 1, "width": 2, "height": 2}})
        })
        .collect();
    let payload = json!([{ "frame": {"x": 0, "y": 0, "width": 400, "height": 800},
        "children": children }]);
    platform
        .hub
        .push_still(HubReply::Body(payload.to_string().into_bytes()));
    let tree = ax(&platform, &ios_target());
    assert_eq!(tree.elements.len(), AX_ELEMENT_LIMIT);
    assert_eq!(tree.elements.last().map(|e| e.id.as_str()), Some("e499"));
    assert!(
        tree.elements
            .iter()
            .all(|e| e.label.chars().count() == MAX_AX_LABEL_CHARS)
    );
}

#[test]
fn ax_bounds_cannot_overflow_or_go_negative_in_layout() {
    let platform = HubPlatform::default();
    platform.hub.push_for("/accessibility", HubReply::Body(serde_json::to_vec(&serde_json::json!({
        "nodes": [
            {"id":0, "bounds":{"right":100, "bottom":200}},
            {"id":1, "text":"Overflow", "bounds":{"left":-1e308_f64,"right":1e308_f64,"top":-20,"bottom":10}},
            {"id":2, "text":"Reversed", "bounds":{"left":50,"right":20,"top":40,"bottom":10}}
        ]
    })).expect("Android fixture")));
    platform.hub.push_for("/ax", HubReply::Body(serde_json::to_vec(&serde_json::json!([
        {"frame":{"width":100,"height":200},"children":[
            {"AXLabel":"Outside", "frame":{"x":-10,"y":1e308_f64,"width":1e308_f64,"height":10}}
        ]}
    ])).expect("iOS fixture")));
    let mut pool = futures::executor::LocalPool::new();
    for target in [target(), ios_target()] {
        let tree = pool
            .run_until(fetch_ax_tree(&platform, &target))
            .expect("AX tree");
        assert!(!tree.elements.is_empty());
        for element in tree.elements {
            for bound in [element.x, element.y, element.width, element.height] {
                assert!((0. ..=1.).contains(&bound), "{element:?}");
            }
        }
    }
}

#[test]
fn ios_bounds_clamp_width_and_height_to_remaining_screen() {
    let platform = HubPlatform::default();
    platform.hub.push_still(HubReply::Body(
        serde_json::to_vec(&json!([
            {"frame": {"width": 100, "height": 200}, "children": [
                {"AXUniqueId": "edge", "AXLabel": "Edge", "type": "Button",
                 "frame": {"x": 80, "y": 150, "width": 50, "height": 100}}
            ]}
        ]))
        .expect("iOS edge fixture"),
    ));
    let tree = ax(&platform, &ios_target());
    assert_eq!(tree.elements.len(), 1);
    let element = &tree.elements[0];
    assert!((element.x - 0.8).abs() < 1e-9, "{element:?}");
    assert!((element.y - 0.75).abs() < 1e-9, "{element:?}");
    assert!(element.x + element.width <= 1.0 + 1e-9, "{element:?}");
    assert!(element.y + element.height <= 1.0 + 1e-9, "{element:?}");
}
