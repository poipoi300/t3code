//! Port of the HTML render page messages (packages/shared/src/htmlRender.ts readers) and the
//! frame's shortcut and zoom policy (apps/web/src/components/files/BrowserDocumentFrame.tsx
//! `HtmlRenderDocument`, apps/web/src/components/chat/HtmlRenderDialog.tsx).
//!
//! Everything here reads data a page posted: a page script can post anything, so each reader
//! takes only the shape TS takes and the shortcut policy decides which app command, if any, a
//! reported key may run.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Value, json};
use t3_contracts::keybindings::{KeybindingShortcut, ResolvedKeybindingRule};

use super::embedded_content::{HtmlRenderReference, html_render_frame_height};
use crate::view_logic::JsTrim;
use crate::view_logic::shell::keybindings::{
    KeyEvent, MatchContext, Modifiers, is_mac_platform, matches_shortcut, normalize_event_key,
    resolve_shortcut_command, shortcut_conflict_key,
};

/// TS `HtmlRenderDialog`: the zoom-out button is disabled at 50%.
pub const HTML_RENDER_MIN_ZOOM: f64 = 0.5;
/// TS `HtmlRenderDialog`: the zoom-in button is disabled at 200%.
pub const HTML_RENDER_MAX_ZOOM: f64 = 2.0;
/// TS `HtmlRenderDialog`: each press moves 25%.
pub const HTML_RENDER_ZOOM_STEP: f64 = 0.25;
/// TS `HTML_RENDER_MAX_TITLE_LENGTH`, which also bounds an image's label.
pub const HTML_RENDER_MAX_TITLE_LENGTH: usize = 200;

const SHORTCUTS_METHOD: &str = "t3/notifications/shortcuts";
const KEY_DOWN_METHOD: &str = "t3/notifications/keydown";
const OPEN_IMAGE_METHOD: &str = "t3/notifications/open-image";
/// Rust only. TS zooms the frame's container (`style.zoom`); a sandboxed guest is a native view
/// the app cannot scale, so the guest's bootstrap zooms its own root on this message.
const ZOOM_METHOD: &str = "t3/notifications/zoom";

/// The next zoom level one step in `direction` (TS: `value ± 0.25`, with the button disabled at
/// the bound).
pub fn step_html_render_zoom(zoom: f64, direction: i8) -> f64 {
    clamp_zoom(zoom + f64::from(direction.signum()) * HTML_RENDER_ZOOM_STEP)
}

/// A level within the dialog's range; anything else (not a number) is 100%.
fn clamp_zoom(zoom: f64) -> f64 {
    if zoom.is_finite() {
        zoom.clamp(HTML_RENDER_MIN_ZOOM, HTML_RENDER_MAX_ZOOM)
    } else {
        1.0
    }
}

/// TS: the reset button's text, `{Math.round(zoom * 100)}%`.
pub fn html_render_zoom_label(zoom: f64) -> String {
    format!("{}%", (zoom * 100.0).round())
}

/// What the dialog's guest is told to zoom to; the level is clamped, so the page never sees one
/// TS could not set.
pub fn html_render_zoom_message(zoom: f64) -> Value {
    json!({"jsonrpc":"2.0","method":ZOOM_METHOD,"params":{"zoom":clamp_zoom(zoom)}})
}

/// TS `HtmlRenderDialog`: the page lays out at `width / zoom` and is as tall as its content, all
/// drawn `zoom` times larger. A zoomed guest reports its content height in its own (zoomed)
/// pixels, as both engines measure a zoomed root, so the height is unzoomed before the TS bounds
/// apply and zoomed again for the frame.
pub fn zoomed_html_render_frame_height(
    reference: &HtmlRenderReference,
    width: f64,
    content_height: Option<f64>,
    zoom: f64,
) -> f64 {
    let zoom = clamp_zoom(zoom);
    html_render_frame_height(
        reference,
        width / zoom,
        content_height.map(|height| height / zoom),
    ) * zoom
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlRenderImage {
    pub src: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlRenderImageRequest {
    pub images: Vec<HtmlRenderImage>,
    pub index: usize,
}

/// TS `readHtmlRenderImageRequest`.
pub fn read_html_render_image_request(data: &Value) -> Option<HtmlRenderImageRequest> {
    let params = read_params(data, OPEN_IMAGE_METHOD)?;
    let clicked = read_image(params.get("src"), params.get("name"))?;
    let mut gallery = Vec::new();
    let mut at = None;
    if let Some(images) = params.get("images").and_then(Value::as_array) {
        let index = params.get("index").and_then(Value::as_f64);
        for (position, entry) in images.iter().enumerate() {
            let Some(image) = entry
                .as_object()
                .and_then(|entry| read_image(entry.get("src"), entry.get("name")))
            else {
                continue;
            };
            // TS compares with `===`: only a number equal to the position matches.
            if index == Some(position as f64) {
                at = Some(gallery.len());
            }
            gallery.push(image);
        }
    }
    match at {
        Some(index) if gallery[index].src == clicked.src => Some(HtmlRenderImageRequest {
            images: gallery,
            index,
        }),
        _ => Some(HtmlRenderImageRequest {
            images: vec![clicked],
            index: 0,
        }),
    }
}

/// TS `readHtmlRenderImage`: published local images arrive as `data:image/` URLs.
fn read_image(src: Option<&Value>, name: Option<&Value>) -> Option<HtmlRenderImage> {
    let src = src?.as_str()?;
    let lower = src.get(..11).unwrap_or(src).to_ascii_lowercase();
    if !(lower.starts_with("http://")
        || lower.starts_with("https://")
        || lower.starts_with("data:image/"))
    {
        return None;
    }
    let trimmed = name.and_then(Value::as_str).map_or("", JsTrim::js_trim);
    // The page sends any alt text; never end the label on half an emoji.
    let mut units = 0;
    let label: String = trimmed
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= HTML_RENDER_MAX_TITLE_LENGTH
        })
        .collect();
    Some(HtmlRenderImage {
        src: src.to_owned(),
        name: if label.is_empty() {
            "Image".into()
        } else {
            label
        },
    })
}

/// The object `params` of a JSON-RPC 2.0 notification of `method`.
fn read_params<'a>(data: &'a Value, method: &str) -> Option<&'a serde_json::Map<String, Value>> {
    if data.get("jsonrpc")?.as_str()? != "2.0" || data.get("method")?.as_str()? != method {
        return None;
    }
    data.get("params")?.as_object()
}

/// The bytes of a page's inline image (`data:image/…;base64,…`), the form published local
/// images take; `None` for a web address or any other form. Rust only: the app draws a page's
/// image itself, so it draws only bytes it was sent, after the UI's raster check, and never
/// fetches an address a page chose.
pub fn inline_image_bytes(src: &str) -> Option<Vec<u8>> {
    let (header, payload) = src.split_once(',')?;
    let header = header.to_ascii_lowercase();
    let media = header.strip_prefix("data:")?.strip_suffix(";base64")?;
    if !media.starts_with("image/") {
        return None;
    }
    crate::mcp_apps::decode_base64(payload)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HtmlRenderKeyDown {
    pub key: String,
    pub code: String,
    pub meta: bool,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub repeat: bool,
}

/// TS `readHtmlRenderKeyDown`.
pub fn read_html_render_key_down(data: &Value) -> Option<HtmlRenderKeyDown> {
    let params = read_params(data, KEY_DOWN_METHOD)?;
    let flag = |name: &str| params.get(name) == Some(&Value::Bool(true));
    Some(HtmlRenderKeyDown {
        key: params.get("key")?.as_str()?.to_owned(),
        code: params.get("code")?.as_str()?.to_owned(),
        meta: flag("metaKey"),
        ctrl: flag("ctrlKey"),
        shift: flag("shiftKey"),
        alt: flag("altKey"),
        repeat: flag("repeat"),
    })
}

impl HtmlRenderKeyDown {
    /// The key as the app's matcher reads one, held or not as the page reported it (TS replays
    /// the page's `repeat`); a page reports no AltGraph state.
    pub fn event(&self) -> KeyEvent {
        KeyEvent {
            key: self.key.clone(),
            code: self.code.clone(),
            modifiers: Modifiers {
                meta: self.meta,
                ctrl: self.ctrl,
                shift: self.shift,
                alt: self.alt,
            },
            event_type: Some("keydown".into()),
            repeat: self.repeat,
            alt_graph: false,
            editable_focus: false,
        }
    }
}

/// TS `HtmlRenderShortcut`, as the page's bootstrap reads it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlRenderShortcut {
    pub key: String,
    pub meta_key: bool,
    pub ctrl_key: bool,
    pub shift_key: bool,
    pub alt_key: bool,
}

/// TS `HTML_RENDER_SHORTCUT_COMMANDS`: the page reports the keys, and a page script can report
/// any key it likes, so only commands that change what the reader sees are here, never one that
/// changes a thread.
pub fn is_html_render_shortcut_command(command: &str) -> bool {
    const COMMANDS: [&str; 14] = [
        "commandPalette.toggle",
        "filePicker.toggle",
        "projectSearch.toggle",
        "chat.find",
        "sidebar.toggle",
        "rightPanel.toggle",
        "rightPanel.toggleMaximized",
        "threadPanel.toggle",
        "terminal.toggle",
        "preview.toggle",
        "navigation.back",
        "navigation.forward",
        "thread.previous",
        "thread.next",
    ];
    // THREAD_JUMP_KEYBINDING_COMMANDS and MODEL_PICKER_JUMP_KEYBINDING_COMMANDS: 1 to 9.
    let jump = |prefix: &str| {
        command
            .strip_prefix(prefix)
            .is_some_and(|n| n.len() == 1 && matches!(n.as_bytes()[0], b'1'..=b'9'))
    };
    COMMANDS.contains(&command) || jump("thread.jump.") || jump("modelPicker.jump.")
}

impl HtmlRenderShortcut {
    /// TS `resolve`: `mod` is Cmd on a Mac and Ctrl elsewhere.
    fn resolve(shortcut: &KeybindingShortcut, platform: &str) -> Self {
        let mac = is_mac_platform(platform);
        Self {
            key: shortcut.key.clone(),
            meta_key: shortcut.meta_key || (shortcut.mod_key && mac),
            ctrl_key: shortcut.ctrl_key || (shortcut.mod_key && !mac),
            shift_key: shortcut.shift_key,
            alt_key: shortcut.alt_key,
        }
    }

    fn matches(&self, event: &KeyEvent, platform: &str) -> bool {
        let shortcut = KeybindingShortcut {
            key: self.key.clone(),
            meta_key: self.meta_key,
            ctrl_key: self.ctrl_key,
            shift_key: self.shift_key,
            alt_key: self.alt_key,
            mod_key: false,
        };
        matches_shortcut(event, &shortcut, platform)
    }
}

/// The shortcuts a page forwards and those it must not (TS: `shortcuts` and `blocked`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HtmlRenderShortcuts {
    pub shortcuts: Vec<HtmlRenderShortcut>,
    pub blocked: Vec<HtmlRenderShortcut>,
}

impl HtmlRenderShortcuts {
    /// TS `HtmlRenderDocument`: `keybindings` are the app's (the primary server's), and
    /// `environment` the thread's environment's own; any binding of another command is blocked,
    /// and only Cmd/Ctrl chords of the allowed commands are forwarded.
    pub fn new(
        keybindings: &[ResolvedKeybindingRule],
        environment: &[ResolvedKeybindingRule],
        platform: &str,
    ) -> Self {
        let blocked = keybindings
            .iter()
            .chain(environment)
            .filter(|rule| !is_html_render_shortcut_command(&rule.command.0))
            .map(|rule| HtmlRenderShortcut::resolve(&rule.shortcut, platform))
            .collect();
        // TS keeps one shortcut per chord, in the order each chord was first bound.
        let mut order = Vec::new();
        let mut by_chord = BTreeMap::new();
        for rule in keybindings {
            let shortcut = &rule.shortcut;
            if is_html_render_shortcut_command(&rule.command.0)
                && (shortcut.meta_key || shortcut.ctrl_key || shortcut.mod_key)
            {
                let chord = shortcut_conflict_key(shortcut, platform);
                if !by_chord.contains_key(&chord) {
                    order.push(chord.clone());
                }
                by_chord.insert(chord, HtmlRenderShortcut::resolve(shortcut, platform));
            }
        }
        let shortcuts = order
            .into_iter()
            .filter_map(|chord| by_chord.remove(&chord))
            .collect();
        Self { shortcuts, blocked }
    }

    /// TS `htmlRenderShortcutsMessage`.
    pub fn message(&self) -> Value {
        json!({"jsonrpc":"2.0","method":SHORTCUTS_METHOD,
            "params":{"shortcuts":self.shortcuts,"blocked":self.blocked}})
    }

    /// TS `isShortcut`: pages can forge key/code pairs, so a pair that matches any other binding
    /// is refused, and a named key must be the shortcut's own.
    pub fn allows(&self, key: &HtmlRenderKeyDown, platform: &str) -> bool {
        let event = key.event();
        let allowed = self
            .shortcuts
            .iter()
            .filter(|shortcut| shortcut.matches(&event, platform))
            .collect::<Vec<_>>();
        !allowed.is_empty()
            && !self
                .blocked
                .iter()
                .any(|shortcut| shortcut.matches(&event, platform))
            && (key.key.encode_utf16().count() == 1
                || key.key == "Dead"
                || allowed
                    .iter()
                    .any(|shortcut| shortcut.key == normalize_event_key(&key.key)))
    }

    /// The command a page's key runs: one the policy forwards, resolved against the app's live
    /// bindings and context the way the replayed key would be (TS re-dispatches the key on the
    /// frame). `None` when the page's key may run nothing.
    pub fn command(
        &self,
        key: &HtmlRenderKeyDown,
        keybindings: &[ResolvedKeybindingRule],
        platform: &str,
        context: &MatchContext,
    ) -> Option<String> {
        if !self.allows(key, platform) {
            return None;
        }
        let command = resolve_shortcut_command(&key.event(), keybindings, platform, context)?;
        is_html_render_shortcut_command(&command.0).then(|| command.0.clone())
    }
}

#[cfg(test)]
#[path = "html_render_controls_tests.rs"]
mod tests;
