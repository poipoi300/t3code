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

/// The most elements one tree draws. TypeScript caps only the iOS tree (`AX_ELEMENT_LIMIT`); this
/// client caps both, since every element becomes a view.
pub const AX_ELEMENT_LIMIT: usize = 500;
/// The largest tree answer read. A full-screen Android hierarchy is tens of KiB; TypeScript reads
/// any size.
pub const MAX_AX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// A label longer than this is cut (the browser truncates it on screen).
pub const MAX_AX_LABEL_CHARS: usize = 200;
const UNEXPECTED_AX: &str = "Unexpected accessibility payload.";

/// One element of the device's accessibility tree, normalized to the displayed screen (0..1).
#[derive(Debug, Clone, PartialEq)]
pub struct AxElement {
    pub id: String,
    pub label: String,
    pub role: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct AxTree {
    pub elements: Vec<AxElement>,
    pub errors: Vec<String>,
}

/// `numberOr`: a finite number, or the fallback.
fn number_or(value: Option<&Value>, fallback: f64) -> f64 {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
        .unwrap_or(fallback)
}

/// Normalizes a screen coordinate or span into `[0, 1]`, guarding against overflow to infinity.
fn norm_bound(value: f64, scale: f64) -> f64 {
    let normalized = value / scale;
    if normalized.is_finite() {
        normalized.clamp(0., 1.)
    } else {
        0.
    }
}

fn text_of(value: Option<&Value>) -> &str {
    value.and_then(Value::as_str).unwrap_or_default()
}

fn label(text: &str) -> String {
    text.chars().take(MAX_AX_LABEL_CHARS).collect()
}

/// `String(node.id ?? "")` for the ids a hub sends: strings and numbers.
fn node_id(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(id)) => label(id),
        Some(Value::Number(number)) => match number.as_f64() {
            Some(id) if id.fract() == 0. && id.abs() < 1e15 => format!("{id:.0}"),
            _ => number.to_string(),
        },
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

fn unexpected(payload: &Value) -> AxTree {
    AxTree {
        elements: Vec::new(),
        errors: vec![label(
            payload
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or(UNEXPECTED_AX),
        )],
    }
}

/// `flattenIosAxTree`.
fn flatten_ios(roots: &[Value]) -> Vec<AxElement> {
    let root_frame = roots
        .first()
        .and_then(|root| root.get("frame"))
        .filter(|frame| frame.is_object());
    let screen_width = number_or(root_frame.and_then(|f| f.get("width")), 1.).max(1.);
    let screen_height = number_or(root_frame.and_then(|f| f.get("height")), 1.).max(1.);
    let mut elements = Vec::new();
    // Depth is bounded by the JSON parser's recursion limit.
    fn visit(node: &Value, path: String, screen: (f64, f64), elements: &mut Vec<AxElement>) {
        if elements.len() >= AX_ELEMENT_LIMIT || !node.is_object() {
            return;
        }
        let Some(frame) = node.get("frame").filter(|frame| frame.is_object()) else {
            return;
        };
        let width = number_or(frame.get("width"), 0.);
        let height = number_or(frame.get("height"), 0.);
        let covers_screen = (width - screen.0).abs() < 0.5 && (height - screen.1).abs() < 0.5;
        if !covers_screen && width > 0. && height > 0. {
            let x = norm_bound(number_or(frame.get("x"), 0.), screen.0);
            let y = norm_bound(number_or(frame.get("y"), 0.), screen.1);
            elements.push(AxElement {
                id: match node.get("AXUniqueId") {
                    Some(Value::String(id)) => label(id),
                    _ => path.clone(),
                },
                label: label(text_of(node.get("AXLabel"))),
                role: label(text_of(node.get("type"))),
                x,
                y,
                width: norm_bound(width, screen.0).min(1. - x),
                height: norm_bound(height, screen.1).min(1. - y),
            });
        }
        if let Some(children) = node.get("children").and_then(Value::as_array) {
            for (index, child) in children.iter().enumerate() {
                visit(child, format!("{path}.{index}"), screen, elements);
            }
        }
    }
    for (index, root) in roots.iter().enumerate() {
        visit(
            root,
            index.to_string(),
            (screen_width, screen_height),
            &mut elements,
        );
    }
    elements
}

/// The Android half of `fetchDeviceAxTree`.
fn flatten_android(payload: &Value) -> Option<Vec<AxElement>> {
    let nodes: Vec<&Value> = payload
        .get("nodes")?
        .as_array()?
        .iter()
        .filter(|node| node.is_object() && node.get("bounds").is_some_and(Value::is_object))
        .collect();
    let root = nodes.first().and_then(|node| node.get("bounds"));
    let screen_width = number_or(root.and_then(|b| b.get("right")), 1.).max(1.);
    let screen_height = number_or(root.and_then(|b| b.get("bottom")), 1.).max(1.);
    let mut elements = Vec::new();
    for node in nodes.iter().skip(1) {
        if elements.len() >= AX_ELEMENT_LIMIT {
            break;
        }
        let bounds = node.get("bounds");
        let left = number_or(bounds.and_then(|b| b.get("left")), 0.).clamp(0., screen_width);
        let top = number_or(bounds.and_then(|b| b.get("top")), 0.).clamp(0., screen_height);
        let right = number_or(bounds.and_then(|b| b.get("right")), left).clamp(left, screen_width);
        let bottom = number_or(bounds.and_then(|b| b.get("bottom")), top).clamp(top, screen_height);
        let x = norm_bound(left, screen_width);
        let y = norm_bound(top, screen_height);
        let width = norm_bound(right - left, screen_width);
        let height = norm_bound(bottom - top, screen_height);
        let text = text_of(node.get("text"));
        let description = text_of(node.get("contentDescription"));
        let name = if text.is_empty() { description } else { text };
        if width >= 0.95 && height >= 0.9 {
            continue;
        }
        if name.is_empty() && node.get("clickable") != Some(&Value::Bool(true)) {
            continue;
        }
        elements.push(AxElement {
            id: node_id(node.get("id")),
            label: label(name),
            role: label(
                text_of(node.get("className"))
                    .rsplit('.')
                    .next()
                    .unwrap_or_default(),
            ),
            x,
            y,
            width,
            height,
        });
    }
    Some(elements)
}

/// `fetchDeviceAxTree`: the element frames the overlay draws over the mirror.
pub async fn fetch_ax_tree<P: Platform>(
    platform: &P,
    target: &DeviceTarget,
) -> Result<AxTree, HubError> {
    let ios = target.platform == t3_contracts::device::DevicePlatform::Ios;
    let id = form_encode(&target.device_id);
    let url = if ios {
        format!(
            "{}/vendor/serve-sim/helper/{}/ax",
            target.access.http_base,
            id.replace('+', "%20")
        )
    } else {
        format!(
            "{}/vendor/serve-emu/api/accessibility?device={id}",
            target.access.http_base
        )
    };
    let request = HttpRequest {
        method: "GET".into(),
        url: target.access.with_query(&url),
        headers: BTreeMap::new(),
        body: Vec::new(),
        credentials: credentials(&target.access),
        max_response_bytes: MAX_AX_RESPONSE_BYTES,
    };
    let response = platform.http(request).await.map_err(|error| {
        HubError::new(
            None,
            if error == PlatformError::TooLarge {
                "The device returned an oversized accessibility tree."
            } else {
                "Could not read the accessibility tree."
            },
        )
    })?;
    if !(200..300).contains(&response.status) {
        return Err(HubError::new(
            Some(response.status),
            format!("Accessibility tree failed ({}).", response.status),
        ));
    }
    let payload: Value =
        serde_json::from_slice(&response.body).map_err(|_| HubError::new(None, UNEXPECTED_AX))?;
    Ok(if ios {
        match payload.as_array() {
            Some(roots) => AxTree {
                elements: flatten_ios(roots),
                errors: Vec::new(),
            },
            None => unexpected(&payload),
        }
    } else {
        match flatten_android(&payload) {
            Some(elements) => AxTree {
                elements,
                errors: Vec::new(),
            },
            None => unexpected(&payload),
        }
    })
}

#[cfg(test)]
#[path = "hub_api_tests.rs"]
mod tests;
