//! The tool actions `useDeviceControls` sends: each body checked the way the contract checks it
//! before it leaves the client.

use serde_json::{Value, json};
use t3_contracts::device::{
    DeviceActionInput, DeviceAppearance, DeviceColorFilter, DeviceHostId, DeviceId,
    DeviceLiquidGlass, DeviceOrientation, DevicePermission, DevicePermissionDecision,
    DeviceTextSize, DeviceToggleSetting,
};

#[derive(Debug, Clone, PartialEq)]
pub enum DeviceActionBody {
    SetAppearance(DeviceAppearance),
    SetTextSize(DeviceTextSize),
    SetToggle(DeviceToggleSetting, bool),
    SetLiquidGlass(DeviceLiquidGlass),
    SetColorFilter(DeviceColorFilter),
    SetOrientation(DeviceOrientation),
    SetLocation {
        latitude: f64,
        longitude: f64,
    },
    ClearLocation,
    SetPermission {
        app_id: String,
        permission: DevicePermission,
        decision: DevicePermissionDecision,
    },
    OpenUrl(String),
    LaunchApp(String),
    TerminateApp(String),
    SendPush {
        app_id: String,
        payload: String,
    },
}

fn trimmed(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

impl DeviceActionBody {
    /// The wire action for one device, or `None` when the body would fail the contract: an empty
    /// app id or URL, or a location outside ±90° / ±180°.
    pub fn into_input(self, host: &DeviceHostId, device: &DeviceId) -> Option<DeviceActionInput> {
        let mut action = match self {
            Self::SetAppearance(value) => json!({"type":"setAppearance","value":value}),
            Self::SetTextSize(value) => json!({"type":"setTextSize","value":value}),
            Self::SetToggle(setting, value) => {
                json!({"type":"setToggle","setting":setting,"value":value})
            }
            Self::SetLiquidGlass(value) => json!({"type":"setLiquidGlass","value":value}),
            Self::SetColorFilter(value) => json!({"type":"setColorFilter","value":value}),
            Self::SetOrientation(value) => json!({"type":"setOrientation","value":value}),
            Self::SetLocation {
                latitude,
                longitude,
            } => {
                if !(latitude.is_finite()
                    && longitude.is_finite()
                    && latitude.abs() <= 90.
                    && longitude.abs() <= 180.)
                {
                    return None;
                }
                json!({"type":"setLocation","latitude":latitude,"longitude":longitude})
            }
            Self::ClearLocation => json!({"type":"clearLocation"}),
            Self::SetPermission {
                app_id,
                permission,
                decision,
            } => json!({"type":"setPermission","appId":trimmed(&app_id)?,
                "permission":permission,"decision":decision}),
            Self::OpenUrl(url) => json!({"type":"openUrl","url":trimmed(&url)?}),
            Self::LaunchApp(app_id) => json!({"type":"launchApp","appId":trimmed(&app_id)?}),
            Self::TerminateApp(app_id) => {
                json!({"type":"terminateApp","appId":trimmed(&app_id)?})
            }
            Self::SendPush { app_id, payload } => {
                json!({"type":"sendPush","appId":trimmed(&app_id)?,"payload":payload})
            }
        };
        let object = action.as_object_mut()?;
        object.insert("hostId".into(), Value::String(host.0.clone()));
        object.insert("deviceId".into(), Value::String(device.0.clone()));
        serde_json::from_value(action).ok()
    }
}

#[cfg(test)]
#[path = "actions_tests.rs"]
mod tests;
