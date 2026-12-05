//! The one place the UI opens an address outside the app, and the only module that may hand a
//! runtime value to NSH's opener or to a link's `href` (`links::tests` guards the crate).
//!
//! TypeScript sends every link through `useOpenLink` → the desktop's `parseSafeExternalUrl` or the
//! web's `isWebUrl`. Here the client owns that policy: `ClientRuntime::external_link` (the address
//! a link may carry) and `ClientRuntime::open_external_url` (`Platform::open_url`, which applies
//! `external_links::safe_external_url` for the host's surface). NSH's own opener refuses only a few
//! schemes and would launch any registered protocol handler (`search-ms:`, `ms-msdt:`,
//! `vscode://file/<UNC>`), so no screen reaches it. Editor links go through the client's editor
//! picker (`Platform::open_editor_link`), never through here.

use std::rc::Rc;

use futures::future::LocalBoxFuture;
use nsh_core::{EventKind, EventPayload, prelude::*};
use t3_client::persistence::external_links::{ExternalUrlSurface, safe_external_url};
use t3_client::platform::{Platform, PlatformError};
use t3_client::preview::browser::BrowserCommandError;
use t3_client::types::ThreadKey;
use t3_client::{ClientError, composition::ClientRuntime};
use t3_contracts::preview::PreviewSessionSnapshot;

use crate::{
    i18n::Text,
    keys::bindings::Keybindings,
    runtime::tasks::TaskOwner,
    screens::panel::{Action, PanelHost},
    ui::toast::{ToastOptions, Variant, show_unknown_delivery, toast_manager},
};

type Check = dyn Fn(&str) -> Option<String>;
type Open = dyn Fn(String) -> LocalBoxFuture<'static, Result<(), PlatformError>>;
type OpenPreview = dyn Fn(
    ThreadKey,
    String,
) -> Option<
    LocalBoxFuture<'static, Result<PreviewSessionSnapshot, BrowserCommandError>>,
>;

/// The client's link policy and opener, provided at the app root
/// (`app::provide_client_services`).
#[derive(Clone)]
pub struct LinkOpener {
    check: Rc<Check>,
    open: Rc<Open>,
    preview: Rc<OpenPreview>,
    /// Where opens run: the opener's maker, so an open outlives the toast or menu that asked.
    tasks: TaskOwner,
}

pub fn link_opener<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> LinkOpener {
    let checking = client.clone();
    let opening = client.clone();
    let preview = client.clone();
    LinkOpener {
        check: Rc::new(move |raw| checking.external_link(raw)),
        open: Rc::new(move |url| opening.open_external_url(url)),
        preview: Rc::new(move |thread, url| preview.browser_preview(thread).open_link_in_app(url)),
        tasks: TaskOwner::here(),
    }
}

/// Without a client (the demo, an unavailable host): web links only, as the web client's
/// `isWebUrl`, opened by NSH after that check.
fn web_only() -> LinkOpener {
    LinkOpener {
        check: Rc::new(|raw| safe_external_url(raw, ExternalUrlSurface::Web)),
        open: Rc::new(|url| {
            Box::pin(async move {
                if safe_external_url(&url, ExternalUrlSurface::Web).is_none() {
                    return Err(PlatformError::InvalidData("Unable to open link.".into()));
                }
                if open_url(url).await {
                    Ok(())
                } else {
                    Err(PlatformError::Unsupported("Unable to open link.".into()))
                }
            })
        }),
        preview: Rc::new(|_, _| None),
        tasks: TaskOwner::here(),
    }
}

/// The opener for this component. Read it in a component body and capture it: contexts are not
/// available in event handlers.
pub fn link_opener_here() -> LinkOpener {
    use_context::<LinkOpener>().unwrap_or_else(|| {
        debug_assert!(
            use_context::<crate::runtime::Rt>().is_none_or(|rt| rt.backend().client().is_none()),
            "LinkOpener is not provided: app::provide_client_services provides it with the client"
        );
        web_only()
    })
}

impl LinkOpener {
    /// The address a link may carry for `raw` (as authored: what the link reports and its
    /// hint shows), or `None` when the policy refuses it.
    pub fn href(&self, raw: &str) -> Option<SharedString> {
        (self.check)(raw).map(|_| SharedString::from(raw.to_owned()))
    }

    /// The normalized address the policy accepts for `raw`, or `None` when it refuses it.
    pub fn checked(&self, raw: &str) -> Option<String> {
        (self.check)(raw)
    }

    /// Opens `raw` outside the app if the policy allows it; a refused address opens nothing
    /// (the platform logs it), as `useOpenLink` shows nothing for a refused link.
    pub fn open(&self, raw: impl Into<String>) {
        self.open_or_else(raw, || {});
    }

    /// [`Self::open`], calling `failed` when the policy refuses `raw` or the host fails to open
    /// it, for a caller that reports either (`openDesktopUpdateReleaseNotes`).
    pub fn open_or_else(&self, raw: impl Into<String>, failed: impl FnOnce() + 'static) {
        let raw = raw.into();
        // The string the policy validated (parsed and normalized) is the string opened; the
        // authored text is only the link's `href`, what is shown and copied.
        let Some(url) = (self.check)(&raw) else {
            log::warn!("Refused to open a link outside the app's policy");
            failed();
            return;
        };
        let open = (self.open)(url);
        self.tasks.spawn(async move {
            if let Err(error) = open.await {
                log::warn!("Could not open the link: {error}");
                failed();
            }
        });
    }
}

/// A link to an address outside the app (NSH's `Link`, `openWith="app"`): its `href` is the
/// address the policy accepts (none when refused, so the platform cannot open it either: the
/// web's `<a href>`, a terminal's hyperlink), and a press opens it through the policy. `on_open`
/// hears the press as the link's own `onOpen` would.
pub fn external_link(
    raw: impl Fn() -> Option<String> + 'static,
    on_open: impl Fn(&str) + 'static,
) -> nsh_base::LinkElement {
    let opener = link_opener_here();
    let checking = opener.clone();
    nsh_base::link()
        .href(move || raw().and_then(|raw| checking.href(&raw)))
        .open_with(nsh_base::LinkOpenWith::App)
        .on_open(move |href: &SharedString| {
            on_open(href);
            opener.open(href.to_string());
        })
}

/// Web links in a thread honor the browser destination. Other links use the host policy.
pub(crate) fn thread_external_link(
    raw: impl Fn() -> Option<String> + 'static,
    thread: Option<ThreadKey>,
) -> nsh_base::LinkElement {
    let opener = link_opener_here();
    let checking = opener.clone();
    let raw = Rc::new(raw);
    let href = raw.clone();
    let panel = use_context::<PanelHost>();
    let keys = use_context::<Keybindings>();
    nsh_base::link()
        .href(move || href().and_then(|raw| checking.href(&raw)))
        .open_with(nsh_base::LinkOpenWith::App)
        // Link's on_open only forwards href. Its root still receives the native press.
        .__listen(
            EventKind::Press,
            (move |event: &EventPayload| {
                let Some(url) = raw().and_then(|href| (opener.check)(&href)) else {
                    return;
                };
                let preview = if prefers_system_browser(event, keys) {
                    None
                } else {
                    thread.clone().zip(panel).and_then(|(thread, panel)| {
                        let open = (opener.preview)(thread.clone(), url.clone())?;
                        Some((thread, panel, open))
                    })
                };
                opener.open_preview_or_external(url, preview);
            })
            .into(),
        )
}

/// Native pointer presses carry their modifiers. Keyboard activation uses the key context.
pub(crate) fn prefers_system_browser(event: &EventPayload, keys: Option<Keybindings>) -> bool {
    match event {
        EventPayload::Press(press) if press.clicks != 0 => {
            press.modifiers.ctrl || press.modifiers.cmd
        }
        _ => keys.is_some_and(|keys| {
            keys.context
                .modifiers
                .with_untracked(|state| state.modifiers.ctrl || state.modifiers.meta)
        }),
    }
}

type PreviewOpen = LocalBoxFuture<'static, Result<PreviewSessionSnapshot, BrowserCommandError>>;

impl LinkOpener {
    /// Opens the preview, or `url` outside the app when there is none or it fails. With no
    /// address to fall back to, a failed preview is reported instead.
    pub(crate) fn open_preview_or_external(
        &self,
        url: impl Into<Option<String>>,
        preview: Option<(ThreadKey, PanelHost, PreviewOpen)>,
    ) {
        let url = url.into();
        let Some((thread, panel, open)) = preview else {
            if let Some(url) = url {
                self.open(url);
            }
            return;
        };
        let opener = self.clone();
        self.tasks.spawn(async move {
            match open.await {
                Ok(snapshot) => panel.apply(&thread, Action::OpenBrowser(Some(snapshot.tab_id.0))),
                Err(error) => {
                    let unknown = matches!(
                        error,
                        BrowserCommandError::Client(ClientError::DeliveryUnknown)
                    );
                    if unknown {
                        show_unknown_delivery();
                    }
                    if let Some(url) = url {
                        opener.open(url);
                    } else if !unknown {
                        toast_manager().add(ToastOptions {
                            variant: Variant::Error,
                            title: Text::from("Unable to open preview"),
                            description: Some(Text::content(error.to_string())),
                            ..Default::default()
                        });
                    }
                }
            };
        });
    }
}

/// A link to a place inside the app (a route path, a workspace file the app opens in its own
/// panel): `openWith="app"`, so nothing is opened outside the app; the caller's `on_open` is
/// how it opens.
pub fn in_app_link(href: impl Fn() -> Option<SharedString> + 'static) -> nsh_base::LinkElement {
    nsh_base::link()
        .href(href)
        .open_with(nsh_base::LinkOpenWith::App)
}

#[cfg(test)]
mod tests {
    /// Every opener and every runtime `href` lives in this module: NSH's `open_url`, a `Link`
    /// that opens with the system, a TextView that opens its links, or `.href(` anywhere else
    /// in `src` fails this test. Reads each file up to its trailing `#[cfg(test)]` module.
    #[test]
    fn only_this_module_opens_addresses_or_sets_link_hrefs() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("source directory") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let relative = path.strip_prefix(&root).expect("under src");
                if relative == std::path::Path::new("runtime/services/links.rs") {
                    continue;
                }
                let source = std::fs::read_to_string(&path).expect("source");
                let source = source.split("#[cfg(test)]").next().unwrap_or_default();
                for (number, line) in source.lines().enumerate() {
                    let code = line.split("//").next().unwrap_or_default();
                    // `.href(` with an argument (a getter such as `location.href()` is fine).
                    let sets_href = code
                        .match_indices(".href(")
                        .any(|(at, _)| !code[at + ".href(".len()..].starts_with(')'));
                    // NSH's opener, not a longer name ending in it (`open_external_url(`).
                    let opens = code.match_indices("open_url(").any(|(at, _)| {
                        code[..at]
                            .chars()
                            .next_back()
                            .is_none_or(|c| !(c.is_alphanumeric() || c == '_'))
                    });
                    let forbidden = sets_href
                        || opens
                        || code.contains("LinkOpenWith::System")
                        || code.contains("TextViewLinks::Open");
                    if forbidden {
                        offenders.push(format!(
                            "{}:{}: {}",
                            relative.display(),
                            number + 1,
                            line.trim()
                        ));
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "open addresses and set link hrefs only through runtime/services/links.rs:\n{}",
            offenders.join("\n")
        );
    }
}
