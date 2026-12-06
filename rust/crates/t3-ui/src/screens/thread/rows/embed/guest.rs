mod html;
mod image;
mod mcp;
pub(crate) use mcp::{FullscreenPin, reader_awaited};

use std::collections::BTreeMap;

use nsh_core::{
    guest::{
        GuestCapabilities, GuestChannelKind, GuestEvent, GuestGeneration, GuestIngressPolicy,
        GuestOptions, GuestPermissions, GuestRef,
    },
    prelude::*,
};
use serde_json::Value;
use t3_client::mcp_apps::{
    GUEST_MESSAGE_BURST, GUEST_MESSAGES_PER_SECOND, MAX_MESSAGE_BYTES, MAX_PENDING_REQUESTS,
};

use crate::{theme::tw, ui::confirm::request_confirm_dialog};

pub(crate) use html::{PageLinks, html_document};
pub(super) use html::{html_dialog_host, html_render};
pub(super) use mcp::mcp_app;

#[derive(Clone)]
struct GuestSession {
    handle: GuestRef,
    document: Signal<Option<GuestGeneration>>,
    stopped: Signal<bool>,
}

impl GuestSession {
    fn new() -> Self {
        Self {
            handle: guest_ref(),
            document: signal(None),
            stopped: signal(false),
        }
    }

    fn event(&self, event: &GuestEvent) -> bool {
        let generation = match event {
            GuestEvent::Load { generation } => *generation,
            GuestEvent::Message(message) => message.generation,
            GuestEvent::Terminated { .. } => {
                self.stopped.set(true);
                return false;
            }
            _ => return false,
        };
        self.bind(generation)
    }

    fn bind(&self, generation: GuestGeneration) -> bool {
        if !generation.is_first() {
            self.stopped.set(true);
            return false;
        }
        if self.stopped.get_untracked() {
            return false;
        }
        if self.document.get_untracked() != Some(generation) {
            self.document.set(Some(generation));
        }
        true
    }

    fn live(&self, generation: GuestGeneration) -> bool {
        self.stopped.try_get() == Some(false) && self.handle.current() == Some(generation)
    }

    fn post(&self, generation: GuestGeneration, message: &Value) {
        if self.live(generation) {
            let _ = self.handle.post(generation, message.to_string());
        }
    }
}

fn guest_view(session: &GuestSession, src: &str, title: &str, permissions: &str) -> SandboxedGuest {
    let capabilities = use_context::<super::GuestAvailability>()
        .map_or_else(GuestCapabilities::default, |capabilities| {
            capabilities.0.get_untracked()
        });
    let mut policy = GuestPermissions::default();
    policy.forms = false;
    policy.fullscreen = permissions
        .split("; ")
        .any(|permission| permission == "fullscreen");
    policy.clipboard_write = permissions
        .split("; ")
        .any(|permission| permission == "clipboard-write");
    let mut ingress = GuestIngressPolicy::default();
    ingress.max_message_bytes = MAX_MESSAGE_BYTES;
    ingress.burst = GUEST_MESSAGE_BURST as u32;
    ingress.per_second = GUEST_MESSAGES_PER_SECOND as u32;
    ingress.max_pending = MAX_PENDING_REQUESTS;
    let mut options = GuestOptions::default();
    options.title = title.into();
    options.permissions = policy;
    options.shared_credentials = cfg!(target_arch = "wasm32")
        && capabilities.available
        && !capabilities.separate_credentials;
    options.ingress = ingress;
    sandboxed_guest(src, options)
        .guest_ref(&session.handle)
        .app_class(tw("w-full shrink-0"))
}

fn activated(activation: Option<bool>) -> bool {
    activation == Some(true)
}

/// Whether the reader is using this frame, for a link it asks to open: the platform says so, or,
/// where it cannot (the web attests no activation), the frame has the page's focus, as a page
/// that opens a link only while its frame is focused (`GuestHtmlRender.tsx`). The reader is
/// asked either way.
fn using_frame(activation: Option<bool>, focused: bool) -> bool {
    activation.unwrap_or(focused)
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

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(target_arch = "wasm32"))]
    use crate::screens::thread::rows::embed::GuestAvailability;
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_core::guest::GuestTermination;
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_engine::{EngineConfig, Root};
    #[cfg(not(target_arch = "wasm32"))]
    use nsh_testing::Headless;
    #[cfg(not(target_arch = "wasm32"))]
    use t3_client::thread_views::embedded_content::HtmlRenderReference;

    #[cfg(not(target_arch = "wasm32"))]
    #[component]
    fn DocumentProbe() -> impl IntoElement {
        let state = GuestSession::new();
        let first = GuestGeneration::from_raw(1);
        let next = GuestGeneration::from_raw(2);
        // Both Message and Load bind the same generation before dispatch.
        assert!(state.bind(first));
        assert_eq!(state.document.get_untracked(), Some(first));
        assert!(state.event(&GuestEvent::Load { generation: first }));
        assert!(!state.event(&GuestEvent::Load { generation: next }));
        assert!(!state.bind(first));

        let coalesced = GuestSession::new();
        assert!(!coalesced.event(&GuestEvent::Load { generation: next }));
        assert!(coalesced.stopped.get_untracked());

        let terminated = GuestSession::new();
        assert!(!terminated.event(&GuestEvent::Terminated {
            generation: None,
            reason: GuestTermination::Unsupported,
        }));
        assert!(terminated.stopped.get_untracked());
        text(SharedString::from("Guest probe finished"))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn first_document_messages_can_precede_load_and_later_documents_stop_the_mount() {
        let mut registry = Registry::new();
        registry.register::<DocumentProbe>();
        let mut app = Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<DocumentProbe>())
        })
        .expect("document probe starts");
        app.wait_for("text:Guest probe finished")
            .expect("event assertions passed");
    }

    #[test]
    fn missing_engine_activation_disallows_privileged_effects_even_if_the_frame_has_focus() {
        assert!(!activated(None));
        assert!(!activated(Some(false)));
        assert!(activated(Some(true)));
    }

    #[test]
    fn a_page_on_the_web_may_ask_to_open_a_link_only_while_its_frame_has_the_focus() {
        // The web attests no activation: the page's focus stands in for it.
        assert!(using_frame(None, true));
        assert!(!using_frame(None, false));
        // Where the engine attests activation, that decides, whatever the focus.
        assert!(using_frame(Some(true), false));
        assert!(!using_frame(Some(false), true));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[component]
    fn WaitsForPlatform() -> impl IntoElement {
        let resolved = signal(false);
        provide_context(GuestAvailability(
            signal(nsh_core::guest::GuestCapabilities::default()),
            resolved,
        ));
        let page = HtmlRenderReference {
            attachment_id: "a".into(),
            title: "Chart".into(),
            height: 100.0,
            heights: Vec::new(),
        };
        let links = PageLinks::web(crate::runtime::services::links::link_opener_here());
        view()
            .child(
                view()
                    .role(AccessibilityRole::Button)
                    .label("Platform answered")
                    .child(text("Platform answered"))
                    .on_press(move || resolved.set(true)),
            )
            .child(html_document("https://x.test/p", page, links))
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[component]
    fn NeverProvided() -> impl IntoElement {
        let page = HtmlRenderReference {
            attachment_id: "a".into(),
            title: "Chart".into(),
            height: 100.0,
            heights: Vec::new(),
        };
        let links = PageLinks::web(crate::runtime::services::links::link_opener_here());
        view()
            .child(text("Page without availability"))
            .child(html_document("https://x.test/p", page, links))
    }

    /// A page that forgets `provide_guest_availability` shows no guest at all, rather than one
    /// that claims the page's credentials as if no other could share them.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn no_guest_is_mounted_by_a_page_that_never_asked_what_guests_can_do() {
        let mut registry = Registry::new();
        registry.register::<NeverProvided>();
        let mut app = Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<NeverProvided>())
        })
        .expect("starts");
        app.wait_for("Page without availability").expect("the page");
        // The headless engine cannot host a sandboxed guest: one that was mounted says so.
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            !app.screen().shows("Unable to load Chart"),
            "mounted without the answer"
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn no_guest_is_mounted_before_the_platform_has_said_how_guests_share_credentials() {
        let mut registry = Registry::new();
        registry.register::<WaitsForPlatform>();
        let mut app = Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<WaitsForPlatform>())
        })
        .expect("starts");
        app.wait_for("role:button[Platform answered]")
            .expect("the page");
        // The headless engine cannot host a sandboxed guest: a guest that was mounted says so.
        assert!(
            !app.screen().shows("Unable to load Chart"),
            "mounted before the answer"
        );
        app.press("role:button[Platform answered]").expect("answer");
        app.wait_for("Unable to load Chart")
            .expect("mounted after the answer");
    }
}
