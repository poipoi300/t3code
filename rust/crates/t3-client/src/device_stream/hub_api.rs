//! One-off requests to the hub: screenshots (`screenshot.ts`) and Android fold (`deviceFold.ts`).

use super::frame::{FrameError, MAX_FRAME_BYTES, validate_image};
use crate::{
    device::{DeviceHubAccess, DeviceTarget, form_encode},
    platform::{Credentials, HttpRequest, Platform, PlatformError},
};
use futures::future::{Either, select};
use serde_json::{Value, json};
use std::collections::BTreeMap;

const SCREENSHOT_TIMEOUT_MS: u64 = 20_000;
/// `DeviceAndroidFoldControls` aborts a fold command after this long.
pub const FOLD_TIMEOUT_MS: u64 = 12_000;
/// A fold answer is a few hundred bytes; the cap is generous and never reached by a real hub.
const MAX_FOLD_RESPONSE: usize = 64 * 1024;

/// A hub request that failed. `status` is the HTTP status when the hub answered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct HubError {
    pub status: Option<u16>,
    pub message: String,
}

impl HubError {
    pub fn unauthorized(&self) -> bool {
        self.status == Some(401)
    }
    fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

fn credentials(access: &DeviceHubAccess) -> Credentials {
    if access.credentials {
        Credentials::Include
    } else {
        Credentials::Omit
    }
}

/// A PNG or JPEG of the device's screen, checked before it is written anywhere.
pub async fn capture_screenshot<P: Platform>(
    platform: &P,
    target: &DeviceTarget,
) -> Result<Vec<u8>, HubError> {
    let request = HttpRequest {
        method: "POST".into(),
        url: target.screenshot_url(),
        headers: BTreeMap::new(),
        body: Vec::new(),
        credentials: credentials(&target.access),
        max_response_bytes: MAX_FRAME_BYTES,
    };
    let failed = || HubError::new(None, "Screenshot capture failed. Try again.");
    let response = match select(
        platform.http(request),
        Box::pin(platform.sleep(SCREENSHOT_TIMEOUT_MS)),
    )
    .await
    {
        Either::Left((Ok(response), _)) => response,
        Either::Left((Err(PlatformError::TooLarge), _)) => {
            return Err(HubError::new(
                None,
                "The device returned an oversized screenshot. Try again.",
            ));
        }
        _ => return Err(failed()),
    };
    if !(200..300).contains(&response.status) {
        return Err(HubError::new(
            Some(response.status),
            format!(
                "Screenshot capture failed ({}). Try again.",
                response.status
            ),
        ));
    }
    if response.body.is_empty() {
        return Err(HubError::new(
            None,
            "The device returned an empty screenshot. Try again.",
        ));
    }
    match validate_image(response.body) {
        Ok(image) => Ok(image.bytes.as_ref().clone()),
        Err(FrameError::TooLarge) => Err(HubError::new(
            None,
            "The device returned an oversized screenshot. Try again.",
        )),
        Err(_) => Err(HubError::new(
            None,
            "The device returned an invalid screenshot. Try again.",
        )),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldPosture {
    Closed,
    Opened,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldReport {
    Closed,
    HalfOpened,
    Opened,
    Flipped,
    Tent,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AndroidFold {
    pub supported: bool,
    pub posture: Option<FoldReport>,
    pub hinge_angle: Option<f64>,
}

impl AndroidFold {
    /// `foldAngle` in `deviceHubAtoms.ts`: the angle the 3D phone shows.
    pub fn angle(&self) -> f64 {
        self.hinge_angle
            .unwrap_or(if self.posture == Some(FoldReport::Closed) {
                0.
            } else {
                180.
            })
    }
}

const UNEXPECTED_FOLD: &str = "Unexpected Android fold response.";

fn parse_fold(payload: &Value) -> Result<AndroidFold, HubError> {
    let bad = || HubError::new(None, UNEXPECTED_FOLD);
    if payload.get("ok") != Some(&Value::Bool(true)) {
        return Err(bad());
    }
    let fold = payload
        .get("fold")
        .filter(|fold| fold.is_object())
        .ok_or_else(bad)?;
    let supported = fold
        .get("supported")
        .and_then(Value::as_bool)
        .ok_or_else(bad)?;
    let posture = match fold.get("posture").ok_or_else(bad)? {
        Value::Null => None,
        Value::String(name) => Some(match name.as_str() {
            "closed" => FoldReport::Closed,
            "half_opened" => FoldReport::HalfOpened,
            "opened" => FoldReport::Opened,
            "flipped" => FoldReport::Flipped,
            "tent" => FoldReport::Tent,
            _ => return Err(bad()),
        }),
        _ => return Err(bad()),
    };
    let hinge_angle = match fold.get("hingeAngle").ok_or_else(bad)? {
        Value::Null => None,
        Value::Number(number) => Some(
            number
                .as_f64()
                .filter(|angle| angle.is_finite())
                .ok_or_else(bad)?,
        ),
        _ => return Err(bad()),
    };
    Ok(AndroidFold {
        supported,
        posture,
        hinge_angle,
    })
}

async fn fold_request<P: Platform>(
    platform: &P,
    access: &DeviceHubAccess,
    device_id: &str,
    posture: Option<FoldPosture>,
) -> Result<AndroidFold, HubError> {
    let url = access.with_query(&format!(
        "{}/vendor/serve-emu/api/fold?device={}",
        access.http_base,
        form_encode(device_id)
    ));
    let mut headers = BTreeMap::new();
    let body = match posture {
        Some(posture) => {
            headers.insert("content-type".into(), "application/json".into());
            json!({"posture": match posture {
                FoldPosture::Closed => "closed",
                FoldPosture::Opened => "opened",
            }})
            .to_string()
            .into_bytes()
        }
        None => Vec::new(),
    };
    let request = HttpRequest {
        method: if posture.is_some() { "POST" } else { "GET" }.into(),
        url,
        headers,
        body,
        credentials: credentials(access),
        max_response_bytes: MAX_FOLD_RESPONSE,
    };
    let response = match select(
        platform.http(request),
        Box::pin(platform.sleep(FOLD_TIMEOUT_MS)),
    )
    .await
    {
        Either::Left((Ok(response), _)) => response,
        Either::Left((Err(_), _)) => {
            return Err(HubError::new(None, "Could not change fold posture."));
        }
        Either::Right(_) => return Err(HubError::new(None, "Fold command timed out.")),
    };
    let payload: Option<Value> = serde_json::from_slice(&response.body).ok();
    if !(200..300).contains(&response.status) {
        let message = payload
            .as_ref()
            .and_then(|payload| payload.get("error"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Fold command failed ({}).", response.status));
        return Err(HubError::new(Some(response.status), message));
    }
    parse_fold(&payload.ok_or_else(|| HubError::new(None, UNEXPECTED_FOLD))?)
}

pub async fn read_android_fold<P: Platform>(
    platform: &P,
    access: &DeviceHubAccess,
    device_id: &str,
) -> Result<AndroidFold, HubError> {
    fold_request(platform, access, device_id, None).await
}

pub async fn set_android_fold<P: Platform>(
    platform: &P,
    access: &DeviceHubAccess,
    device_id: &str,
    posture: FoldPosture,
) -> Result<AndroidFold, HubError> {
    fold_request(platform, access, device_id, Some(posture)).await
}

#[cfg(test)]
#[path = "hub_api_tests.rs"]
mod tests;
