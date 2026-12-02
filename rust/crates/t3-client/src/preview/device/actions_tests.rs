use super::*;
use serde_json::json;
use t3_contracts::device::DeviceTextSize;

fn ids() -> (DeviceHostId, DeviceId) {
    (
        serde_json::from_value(json!("local")).expect("host"),
        serde_json::from_value(json!("pixel")).expect("device"),
    )
}

fn wire(body: DeviceActionBody) -> Option<Value> {
    let (host, device) = ids();
    body.into_input(&host, &device)
        .map(|input| serde_json::to_value(input).expect("wire"))
}

#[test]
fn every_action_names_its_host_and_device() {
    assert_eq!(
        wire(DeviceActionBody::SetTextSize(DeviceTextSize::ExtraLarge)),
        Some(
            json!({"hostId":"local","deviceId":"pixel","type":"setTextSize","value":"extra-large"})
        )
    );
    assert_eq!(
        wire(DeviceActionBody::SetToggle(
            DeviceToggleSetting::NetworkEnabled,
            false
        )),
        Some(
            json!({"hostId":"local","deviceId":"pixel","type":"setToggle",
            "setting":"networkEnabled","value":false})
        )
    );
    assert_eq!(
        wire(DeviceActionBody::SetOrientation(
            DeviceOrientation::LandscapeLeft
        )),
        Some(
            json!({"hostId":"local","deviceId":"pixel","type":"setOrientation","value":"landscape_left"})
        )
    );
    assert_eq!(
        wire(DeviceActionBody::SetPermission {
            app_id: "  com.example.app ".into(),
            permission: DevicePermission::MediaLibrary,
            decision: DevicePermissionDecision::Revoke,
        }),
        Some(
            json!({"hostId":"local","deviceId":"pixel","type":"setPermission",
            "appId":"com.example.app","permission":"media-library","decision":"revoke"})
        )
    );
}

#[test]
fn bodies_the_contract_would_reject_never_become_actions() {
    for (latitude, longitude) in [
        (90.1, 0.),
        (-90.1, 0.),
        (0., 180.1),
        (0., -180.1),
        (f64::NAN, 0.),
        (0., f64::INFINITY),
    ] {
        assert_eq!(
            wire(DeviceActionBody::SetLocation {
                latitude,
                longitude
            }),
            None,
            "{latitude},{longitude}"
        );
    }
    assert!(
        wire(DeviceActionBody::SetLocation {
            latitude: -90.,
            longitude: 180.
        })
        .is_some()
    );
    for blank in ["", "   ", "\n\t"] {
        assert_eq!(wire(DeviceActionBody::OpenUrl(blank.into())), None);
        assert_eq!(wire(DeviceActionBody::LaunchApp(blank.into())), None);
        assert_eq!(wire(DeviceActionBody::TerminateApp(blank.into())), None);
        assert_eq!(
            wire(DeviceActionBody::SendPush {
                app_id: blank.into(),
                payload: "x".into()
            }),
            None
        );
        assert_eq!(
            wire(DeviceActionBody::SetPermission {
                app_id: blank.into(),
                permission: DevicePermission::Camera,
                decision: DevicePermissionDecision::Grant,
            }),
            None
        );
    }
}
