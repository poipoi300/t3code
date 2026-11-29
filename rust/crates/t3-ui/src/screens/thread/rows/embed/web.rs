mod html;
mod mcp;

use std::collections::BTreeMap;

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::mcp_apps::{GUEST_MESSAGE_BURST, GUEST_MESSAGES_PER_SECOND, MAX_MESSAGE_BYTES};
use t3_client::thread_views::embedded_content::MAX_DOWNLOAD_BYTES;

use crate::{theme::tw, ui::confirm::request_confirm_dialog};

pub(super) use html::{html_dialog_host, html_render};
pub(super) use mcp::mcp_app;

fn guest_document(src: &str, title: &str, permissions: &str, mcp: bool) -> String {
    let config = json!({
        "url": src, "title": title, "permissions": permissions, "mcp": mcp,
        "bytes": MAX_MESSAGE_BYTES, "rate": GUEST_MESSAGES_PER_SECOND, "burst": GUEST_MESSAGE_BURST,
        "downloadBytes": MAX_DOWNLOAD_BYTES,
    })
    .to_string()
    .replace('<', r"\u003c");
    format!(
        "<!doctype html><body>{}",
        include_str!("guest_bridge.html").replace("__T3_GUEST_CONFIG__", &config)
    )
}

fn guest_view(handle: ElementRef, src: &str, title: &str, permissions: &str, mcp: bool) -> WebView {
    web_view_html(guest_document(src, title, permissions, mcp), None)
        .element_ref(&handle)
        .app_class(tw("w-full shrink-0"))
}

fn send(handle: ElementRef, message: &Value) {
    let message = message.to_string();
    if message.len() <= MAX_MESSAGE_BYTES {
        handle.post_message(format!("P{message}"));
    }
}

fn guest_message(data: &str) -> Option<(bool, &str)> {
    if data.len() > MAX_MESSAGE_BYTES + 1 {
        return None;
    }
    match data.as_bytes().first()? {
        b'0' => Some((false, &data[1..])),
        b'1' => Some((true, &data[1..])),
        _ => None,
    }
}

fn appearance() -> &'static str {
    if dark() { "dark" } else { "light" }
}

fn theme_variables() -> BTreeMap<String, String> {
    let tokens = tokens();
    let mut values: BTreeMap<_, _> = [
        ("background", "background"),
        ("foreground", "foreground"),
        ("muted", "muted"),
        ("muted-foreground", "muted-foreground"),
        ("card", "card"),
        ("card-foreground", "card-foreground"),
        ("popover", "popover"),
        ("popover-foreground", "popover-foreground"),
        ("secondary", "secondary"),
        ("secondary-foreground", "secondary-foreground"),
        ("border", "border"),
        ("input", "input"),
        ("ring", "ring"),
        ("primary", "primary"),
        ("primary-foreground", "primary-foreground"),
        ("accent", "primary"),
        ("accent-foreground", "primary-foreground"),
        ("accent-surface", "accent"),
        ("accent-surface-foreground", "accent-foreground"),
        ("destructive", "destructive"),
        ("destructive-foreground", "destructive-foreground"),
        ("destructive-surface", "error-surface"),
        ("warning", "warning"),
        ("warning-foreground", "warning-foreground"),
        ("warning-surface", "warning-surface"),
        ("success", "success"),
        ("info", "info"),
        ("code-background", "code"),
        ("code-foreground", "code-foreground"),
        ("chart-1", "primary"),
    ]
    .into_iter()
    .filter_map(|(name, token)| {
        tokens
            .color(token)
            .map(|value| (format!("--{name}"), color(value).to_string()))
    })
    .collect();
    let charts = if dark() {
        ["#2dd4bf", "#fbbf24", "#c084fc", "#fb7185", "#a3e635"]
    } else {
        ["#0d9488", "#d97706", "#9333ea", "#e11d48", "#65a30d"]
    };
    values.extend(
        charts
            .into_iter()
            .enumerate()
            .map(|(i, value)| (format!("--chart-{}", i + 2), value.into())),
    );
    values.extend([
        (
            "--font-sans".into(),
            r#"-apple-system, BlinkMacSystemFont, "Segoe UI", system-ui, sans-serif"#.into(),
        ),
        (
            "--font-mono".into(),
            r#""SF Mono", "SFMono-Regular", Menlo, Consolas, "Liberation Mono", monospace"#.into(),
        ),
        ("--radius".into(), "0.625rem".into()),
        (
            "--success-foreground".into(),
            (if dark() { "#34d399" } else { "#047857" }).into(),
        ),
        (
            "--info-foreground".into(),
            (if dark() { "#60a5fa" } else { "#1d4ed8" }).into(),
        ),
    ]);
    values
}

async fn ask(message: String) -> bool {
    match request_confirm_dialog(message, None) {
        Some(answer) => answer.await,
        None => false,
    }
}

fn unavailable(title: String) -> impl IntoElement {
    text(SharedString::from(format!("Unable to load {title}")))
        .app_class(tw("px-3 py-2 text-xs text-muted-foreground"))
}
