use crate::{Error, Result, lock};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

pub const TAB_GONE_CODE: u16 = 4404;
pub const MAX_SOCKET_BUFFER_BYTES: usize = 8 * 1024 * 1024;
pub const VIEWER_OUTPUT_LIMIT: usize = 64;

#[derive(Debug, Clone)]
pub enum ViewerOutput {
    /// `navigation` is the worker's count of main-frame commits on the viewer's session when the
    /// frame was painted; `None` from a worker that does not count them.
    Frame {
        data: Vec<u8>,
        frame_id: u64,
        navigation: Option<u64>,
    },
    Message(Value),
    Gone,
    Reconnect,
}
impl ViewerOutput {
    fn state_kind(&self) -> Option<&str> {
        match self {
            Self::Message(value) => value["type"].as_str(),
            Self::Gone => Some("gone"),
            Self::Reconnect => Some("reconnect"),
            _ => None,
        }
    }
}
#[derive(Default)]
struct Buffer {
    items: VecDeque<ViewerOutput>,
    closed: bool,
}
#[derive(Clone, Default)]
pub struct ViewerQueue {
    buffer: Arc<Mutex<Buffer>>,
    ready: Arc<Notify>,
}
impl ViewerQueue {
    /// Returns dropped frame ids; every one must be acknowledged to release Chromium.
    pub fn push(&self, output: ViewerOutput) -> Vec<u64> {
        let mut buffer = lock(&self.buffer);
        let mut dropped = Vec::new();
        if buffer.closed {
            if let ViewerOutput::Frame { frame_id, .. } = output {
                dropped.push(frame_id);
            }
            return dropped;
        }
        if buffer.items.len() < VIEWER_OUTPUT_LIMIT {
            buffer.items.push_back(output);
        } else if let ViewerOutput::Frame { frame_id, .. } = output {
            dropped.push(frame_id);
        } else if matches!(
            output.state_kind(),
            Some("gone" | "reconnect" | "control" | "viewport" | "navigation" | "fileChooser")
        ) {
            buffer.items.push_back(output);
            let all = std::mem::take(&mut buffer.items);
            let control = all
                .iter()
                .rfind(|item| item.state_kind() == Some("control"))
                .cloned();
            let viewport = all
                .iter()
                .rfind(|item| item.state_kind() == Some("viewport"))
                .cloned();
            // Only the latest commit matters: it is what decides whether a frame is current.
            let navigation = all
                .iter()
                .rfind(|item| item.state_kind() == Some("navigation"))
                .cloned();
            let mut rest = VecDeque::new();
            for item in all {
                match item {
                    ViewerOutput::Frame { frame_id, .. } => dropped.push(frame_id),
                    item if matches!(
                        item.state_kind(),
                        Some("control" | "viewport" | "navigation")
                    ) => {}
                    item => rest.push_back(item),
                }
            }
            let keep = VIEWER_OUTPUT_LIMIT
                - usize::from(control.is_some())
                - usize::from(viewport.is_some())
                - usize::from(navigation.is_some());
            while rest.len() > keep {
                rest.pop_front();
            }
            rest.extend(control);
            rest.extend(viewport);
            rest.extend(navigation);
            buffer.items = rest;
        }
        self.ready.notify_one();
        dropped
    }
    pub async fn recv(&self) -> Option<ViewerOutput> {
        loop {
            let ready = self.ready.notified();
            {
                let mut buffer = lock(&self.buffer);
                if let Some(item) = buffer.items.pop_front() {
                    return Some(item);
                }
                if buffer.closed {
                    return None;
                }
            }
            ready.await;
        }
    }
    pub fn close(&self) {
        lock(&self.buffer).closed = true;
        self.ready.notify_waiters();
    }
}

/// A frame to put on the wire, with the navigation it was painted for.
pub type WireFrame = (Vec<u8>, Option<u64>);

/// Transport-neutral WebSocket pacing: one frame on the wire, one newest frame waiting.
#[derive(Default)]
pub struct FrameFlow {
    in_flight: Option<u64>,
    pending: Option<(WireFrame, u64)>,
}
impl FrameFlow {
    pub fn offer(
        &mut self,
        data: Vec<u8>,
        id: u64,
        navigation: Option<u64>,
    ) -> (Option<WireFrame>, Option<u64>) {
        if self.in_flight.is_none() {
            self.in_flight = Some(id);
            return (Some((data, navigation)), None);
        }
        let replaced = self
            .pending
            .replace(((data, navigation), id))
            .map(|(_, id)| id);
        (None, replaced)
    }
    pub fn ack(&mut self) -> (Option<WireFrame>, Option<u64>) {
        let ack = self.in_flight.take();
        let next = self.pending.take().map(|(frame, id)| {
            self.in_flight = Some(id);
            frame
        });
        (next, ack)
    }
    pub fn drain(&mut self) -> Vec<u64> {
        self.in_flight
            .take()
            .into_iter()
            .chain(self.pending.take().map(|(_, id)| id))
            .collect()
    }
}

/// Binary frames are bare JPEG, so a frame's navigation travels as a text message just before it.
/// A frame held back by [`FrameFlow`] can reach the viewer after a later `navigation` message;
/// the tag lets the viewer tell it from a frame of the new page. Viewers that do not know the
/// message ignore it.
#[derive(Default)]
pub struct FrameTag {
    sent: Option<Option<u64>>,
}
impl FrameTag {
    /// The message to send before a frame painted for `navigation`, when the viewer does not
    /// already hold that tag.
    pub fn before(&mut self, navigation: Option<u64>) -> Option<Value> {
        let previous = self.sent.replace(navigation);
        let changed = match previous {
            Some(previous) => previous != navigation,
            None => navigation.is_some(),
        };
        changed.then(|| json!({"type":"frameNavigation","navigationId":navigation}))
    }
}
pub fn check_socket_buffer(queued: usize, next: usize) -> Result<()> {
    if queued.saturating_add(next).saturating_add(14) > MAX_SOCKET_BUFFER_BYTES {
        return Err(Error::Io(
            "Slow preview viewer exceeded socket buffer limit".into(),
        ));
    }
    Ok(())
}
pub fn parse_driver_output(value: Value) -> Result<ViewerOutput> {
    Ok(match value["type"].as_str() {
        Some("frame") => ViewerOutput::Frame {
            data: STANDARD
                .decode(
                    value["data"]
                        .as_str()
                        .ok_or_else(|| Error::InvalidInput("Missing frame data".into()))?,
                )
                .map_err(|e| Error::InvalidInput(e.to_string()))?,
            frame_id: value["frameId"]
                .as_u64()
                .ok_or_else(|| Error::InvalidInput("Missing frame id".into()))?,
            navigation: value["navigationId"].as_u64(),
        },
        Some("gone") => ViewerOutput::Gone,
        Some("reconnect") => ViewerOutput::Reconnect,
        Some(
            "viewport" | "control" | "clipboard" | "download" | "fileChooser" | "fileChooserClosed"
            | "popup" | "pointer" | "probe" | "findInPageResult" | "navigation",
        ) => ViewerOutput::Message(value),
        _ => return Err(Error::InvalidInput("Unknown viewer output".into())),
    })
}

pub fn control_message(
    can_operate: bool,
    controller: &str,
    generation: u64,
    dialog: Value,
) -> ViewerOutput {
    ViewerOutput::Message(
        json!({"type":"control","canOperate":can_operate,"controller":controller,"generation":generation,"dialog":dialog,"findInPage":true}),
    )
}

pub fn int_param(value: Option<&str>, fallback: u32, max: u32) -> u32 {
    value
        .and_then(|value| {
            let value = value.trim_matches(|c| {
                matches!(c,
                    '\u{9}'..='\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' |
                    '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}'
                )
            });
            let radix = match value.get(..2) {
                Some("0x" | "0X") => 16,
                Some("0b" | "0B") => 2,
                Some("0o" | "0O") => 8,
                _ => return value.parse::<f64>().ok(),
            };
            let digits = &value[2..];
            if digits.is_empty() {
                return None;
            }
            digits.chars().try_fold(0.0, |total, digit| {
                digit
                    .to_digit(radix)
                    .map(|digit| total * f64::from(radix) + f64::from(digit))
            })
        })
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n.round().min(max as f64) as u32)
        .unwrap_or(fallback)
}

pub fn host_setup(error: &Error) -> Option<t3_contracts::preview::PreviewStreamHostSetup> {
    use t3_contracts::preview::{PreviewHostSetupNeed, PreviewStreamHostSetup};
    let Error::Operation {
        tag,
        detail: Some(detail),
        ..
    } = error
    else {
        return None;
    };
    let need = match tag.as_str() {
        "PreviewBrowserSandboxError" => PreviewHostSetupNeed::Sandbox,
        "PreviewBrowserLibrariesError" => PreviewHostSetupNeed::Libraries,
        _ => return None,
    };
    Some(PreviewStreamHostSetup {
        need,
        command: detail["setupCommand"].as_str()?.into(),
    })
}

#[cfg(test)]
mod query_tests {
    #[test]
    fn query_numbers_match_javascript_number_and_rounding() {
        for (input, expected) in [
            (None, 70),
            (Some(""), 70),
            (Some("0"), 70),
            (Some("-1"), 70),
            (Some("NaN"), 70),
            (Some("Infinity"), 70),
            (Some("1_0"), 70),
            (Some("0x20"), 32),
            (Some("0B100000"), 32),
            (Some("0o40"), 32),
            (Some("\u{feff} 32.5 \u{a0}"), 33),
            (Some("0.1"), 0),
            (Some("99999"), 100),
        ] {
            assert_eq!(super::int_param(input, 70, 100), expected, "{input:?}");
        }
    }
}
