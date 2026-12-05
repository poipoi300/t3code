use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    mcp_apps::{
        AppDownload, AppEffect, AppFailure, AppOperation, GuestGeneration, McpAppHost,
        McpAppRequests, downloads::DownloadBytes, mcp_app_style_variables,
    },
    platform::Platform,
    services::asset_urls::AssetUrls,
    thread_views::embedded_content::{
        HTML_RENDER_COLUMN_WIDTH, MCP_APP_DEFAULT_HEIGHT, MCP_APP_MAX_HEIGHT, clamp_mcp_app_height,
        mcp_app_initial_url,
    },
};

use crate::{
    i18n::t,
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        confirm::is_confirm_dialog_active,
        icon::Icon,
    },
};

use super::super::McpAppRow;
use super::{
    GuestChannelKind, GuestEvent, GuestGeneration as DocumentGeneration, GuestSession, activated,
    appearance, ask, guest_view, theme_variables, unavailable,
};

/// The `sandbox` host capability: what the app's metadata asked for, minus what the signed asset route
/// refuses. That route answers with `frame-src 'none'`, so `frameDomains` would promise nested frames
/// the document can never open.
fn host_sandbox(csp: Option<Value>, permissions: Option<Value>) -> Value {
    let mut csp = csp;
    if let Some(Value::Object(csp)) = csp.as_mut() {
        csp.remove("frameDomains");
    }
    Value::Object(
        [("csp", csp), ("permissions", permissions)]
            .into_iter()
            .filter_map(|(key, value)| {
                value
                    .filter(Value::is_object)
                    .map(|value| (key.into(), value))
            })
            .collect(),
    )
}

/// How the app shows (TS `McpAppDisplayMode`; T3 offers no picture-in-picture).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DisplayMode {
    Inline,
    Fullscreen,
}

impl DisplayMode {
    fn name(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Fullscreen => "fullscreen",
        }
    }
}

thread_local! {
    /// The one app shown full screen (TS: the element marked `data-mcp-app-fullscreen`).
    static FULLSCREEN: Cell<Option<u64>> = const { Cell::new(None) };
    static NEXT_FRAME: Cell<u64> = const { Cell::new(0) };
}

/// TS MessagesTimeline's `fullscreenAppRowId`: the guest view shown over this timeline, by its
/// frame id. While one is, the timeline does not follow its end (TS `maintainScrollAtEnd` off and
/// the row always rendered), so rows streamed in below never scroll that row out of the list and
/// unmount the app with its state. Only the host sets it: an app is full screen only through
/// [`AppFrame::request_display_mode`]'s checks (the reader's own activation in the app).
#[derive(Clone, Copy)]
pub(crate) struct FullscreenPin(Signal<Option<u64>>);

impl FullscreenPin {
    /// A pin for the timeline built under this call.
    pub(crate) fn provide() -> Self {
        let pin = Self(signal(None));
        provide_context(pin);
        pin
    }

    /// Whether a view is shown full screen over the timeline (tracked).
    pub(crate) fn held(self) -> bool {
        self.0.with(Option::is_some)
    }

    /// `id` is shown full screen over the timeline, or no longer is. A view releases only its own
    /// pin; the timeline may already be gone.
    pub(super) fn set(self, id: u64, fullscreen: bool) {
        let current = untracked(|| self.0.try_get()).flatten();
        let next = if fullscreen {
            Some(id)
        } else if current == Some(id) {
            None
        } else {
            return;
        };
        if current != next {
            self.0.try_set(next);
        }
    }
}

pub(super) fn next_frame_id() -> u64 {
    NEXT_FRAME.with(|next| {
        next.set(next.get() + 1);
        next.get()
    })
}

/// Whether the platform saves an app's files: where it has a save dialog and a file system. The
/// web's guests get no `downloadFile` capability (a page there cannot hand the browser a file).
fn downloads_supported() -> bool {
    crate::runtime::save::saves_supported()
}

pub(crate) fn mcp_app<P: Platform + Clone + 'static>(
    request: ReadSignal<McpAppRow>,
    client: ClientRuntime<P>,
    awaiting: Memo<bool>,
) -> AnyElement {
    let row = request.get_untracked();
    let revision = computed(move || request.with(|request| request.revision.clone()));
    let closed = signal(false);
    dynamic(move || {
        if closed.get() {
            let title = format!("The {} app was closed", row.app.server);
            return view()
                .app_class(tw("flex-row items-center justify-between gap-2 px-3 py-2"))
                .child(text(SharedString::from(title)))
                .child(button(
                    ButtonContent::Label(t("Show app")),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    move || closed.set(false),
                ))
                .into_element();
        }
        untracked(|| mount_mcp(row.clone(), client.clone(), closed, revision, awaiting))
    })
    .into_element()
}

fn mount_mcp<P: Platform + Clone + 'static>(
    row: McpAppRow,
    client: ClientRuntime<P>,
    closed: Signal<bool>,
    revision: Memo<String>,
    awaiting: Memo<bool>,
) -> AnyElement {
    let loaded = signal(None::<Result<String, ()>>);
    let assets = client.asset_urls();
    let initial_appearance = appearance();
    watch({
        let (assets, env, resource) = (
            assets.clone(),
            row.source.environment.clone(),
            row.resource.clone(),
        );
        async move {
            let src = assets
                .first_document(env, resource)
                .await
                .ok()
                .and_then(|load| mcp_app_initial_url(&load.src, initial_appearance));
            loaded.set(Some(src.ok_or(())));
        }
    });
    dynamic(move || {
        let loaded = loaded.get()?;
        Some(untracked(|| match loaded {
            Ok(src) => mcp_document(
                &src,
                row.clone(),
                client.clone(),
                closed,
                revision,
                awaiting,
            ),
            Err(()) => unavailable(format!("the {} app", row.app.server)).into_element(),
        }))
    })
    .into_element()
}

#[derive(Clone)]
struct AppFrame<P: Platform + Clone + 'static> {
    generation: GuestGeneration,
    host: Rc<RefCell<McpAppHost>>,
    client: ClientRuntime<P>,
    requests: McpAppRequests<P>,
    assets: AssetUrls<P>,
    session: GuestSession,
    owner: TaskOwner,
    server: String,
    height: Signal<f64>,
    closed: Signal<bool>,
    opening_link: Signal<bool>,
    /// TS `displayMode`, and this frame's claim on the one full-screen slot.
    display: Signal<DisplayMode>,
    id: u64,
    fullscreen_supported: bool,
    /// The conversation waits for the reader (an approval): the app steps aside (TS `awaitingUser`).
    awaiting: Memo<bool>,
    /// A download is being confirmed or saved; the app's next one is refused meanwhile.
    saving: Signal<bool>,
    /// The timeline this app is in, held while the app is full screen.
    pin: Option<FullscreenPin>,
}

impl<P: Platform + Clone + 'static> AppFrame<P> {
    pub(super) fn show(&self, mode: DisplayMode) {
        FULLSCREEN.with(|slot| match mode {
            DisplayMode::Fullscreen => slot.set(Some(self.id)),
            DisplayMode::Inline if slot.get() == Some(self.id) => slot.set(None),
            DisplayMode::Inline => {}
        });
        if let Some(pin) = self.pin {
            pin.set(self.id, mode == DisplayMode::Fullscreen);
        }
        let _ = self.display.try_set(mode);
    }

    /// TS `requestDisplayMode`: full screen only for the reader's own click or key in this app
    /// (the engine attests it), never while the conversation waits for the reader, a confirmation
    /// is open or another app is full screen. Anything else keeps the current mode.
    pub(super) fn request_display_mode(&self, mode: &str, active: bool) -> DisplayMode {
        let current = self.display.get_untracked();
        match mode {
            "inline" => {
                self.show(DisplayMode::Inline);
                DisplayMode::Inline
            }
            "fullscreen"
                if self.fullscreen_supported
                    && active
                    && !self.awaiting.get_untracked()
                    && !is_confirm_dialog_active()
                    && FULLSCREEN.with(|slot| slot.get().is_none_or(|id| id == self.id)) =>
            {
                self.show(DisplayMode::Fullscreen);
                DisplayMode::Fullscreen
            }
            _ => current,
        }
    }

    /// TS `ask`: the app returns inline so a question about it is never under it.
    async fn ask(&self, prompt: String) -> bool {
        self.show(DisplayMode::Inline);
        ask(prompt).await
    }

    fn receive(&self, event: &GuestEvent) {
        if !self.session.event(event) {
            self.generation.close();
            return;
        }
        let GuestEvent::Message(message) = event else {
            return;
        };
        let generation = message.generation;
        if message.channel != GuestChannelKind::Port || !self.live(generation) {
            return;
        }
        let effects = self.host.borrow_mut().receive_json(
            &self.generation,
            self.assets.monotonic_ms(),
            &message.data,
        );
        self.apply(effects, generation, activated(message.activated));
    }

    fn live(&self, generation: DocumentGeneration) -> bool {
        self.generation.is_live() && self.session.live(generation)
    }

    fn apply_current(&self, effects: Vec<AppEffect>) {
        if let Some(generation) = self.session.document.get_untracked() {
            self.apply(effects, generation, false);
        }
    }

    fn apply(&self, effects: Vec<AppEffect>, generation: DocumentGeneration, active: bool) {
        for effect in effects {
            // The host closes its generation before it reports `Disposed`, so a liveness check first
            // would never let a cooperative teardown mark the frame closed.
            if matches!(effect, AppEffect::Disposed) {
                self.closed.set(true);
                return;
            }
            if !self.live(generation) {
                return;
            }
            match effect {
                AppEffect::Post(message) => self.session.post(generation, &message),
                // A full-screen app reports the screen's height; the inline height stays.
                AppEffect::SizeChanged {
                    height: Some(height),
                    ..
                } if self.display.get_untracked() == DisplayMode::Inline => {
                    self.height.set(clamp_mcp_app_height(height));
                }
                AppEffect::SizeChanged { .. } => {}
                AppEffect::Run { token, operation } => {
                    let frame = self.clone();
                    self.owner.spawn(async move {
                        let result = frame.run(operation, generation, active).await;
                        if frame.live(generation) {
                            let effects = frame.host.borrow_mut().complete(token, result);
                            frame.apply(effects, generation, false);
                        }
                    });
                }
                // TS onRequestTeardown: a full-screen app is returned inline first.
                AppEffect::RequestTeardown
                    if self.display.get_untracked() == DisplayMode::Fullscreen =>
                {
                    self.show(DisplayMode::Inline);
                }
                AppEffect::RequestTeardown => {
                    let effects = self.host.borrow_mut().teardown(self.assets.monotonic_ms());
                    let waiting = matches!(effects.as_slice(), [AppEffect::Post(_)]);
                    self.apply(effects, generation, false);
                    if waiting {
                        let frame = self.clone();
                        self.owner.spawn(async move {
                            frame.assets.delay_ms(2_000).await;
                            if frame.live(generation) {
                                let effects =
                                    frame.host.borrow_mut().tick(frame.assets.monotonic_ms());
                                frame.apply(effects, generation, false);
                            }
                        });
                    }
                }
                // Handled above, before the liveness check.
                AppEffect::Disposed => {}
            }
        }
    }

    async fn run(
        &self,
        operation: AppOperation,
        generation: DocumentGeneration,
        active: bool,
    ) -> Result<Value, AppFailure> {
        if !self.live(generation) {
            return Err(AppFailure::Refused("The app document is closed.".into()));
        }
        match operation {
            AppOperation::OpenLink(raw) => {
                let url = self
                    .client
                    .external_link(&raw)
                    .filter(|url| url.starts_with("https://") || url.starts_with("http://"));
                let Some(url) = url.filter(|_| active) else {
                    return Err(AppFailure::Refused(
                        "Links open only from a click in the app.".into(),
                    ));
                };
                if self.opening_link.get_untracked() {
                    return Err(AppFailure::Refused(
                        "A link is already awaiting confirmation.".into(),
                    ));
                }
                self.opening_link.set(true);
                let approved = self.ask(format!("Open {url}?")).await;
                let _ = self.opening_link.try_set(false);
                if !approved || !self.live(generation) {
                    return Err(AppFailure::Refused("Declined by the user.".into()));
                }
                self.client
                    .open_external_url(url)
                    .await
                    .map_err(|error| AppFailure::Failed(error.to_string()))?;
                Ok(json!({}))
            }
            AppOperation::DisplayMode(mode) => {
                Ok(json!(self.request_display_mode(&mode, active).name()))
            }
            AppOperation::Download(files) => {
                if !downloads_supported() {
                    return Err(AppFailure::Refused("App downloads are unavailable.".into()));
                }
                one_at_a_time(
                    self.saving,
                    "A download is already awaiting confirmation.",
                    self.download(files, generation),
                )
                .await
            }
            operation => {
                self.requests
                    .run(operation, &self.server, |prompt| async move {
                        self.live(generation) && self.ask(prompt).await && self.live(generation)
                    })
                    .await
            }
        }
    }

    /// TS `downloadFile`: asked once, then each file read (a linked one from the server), checked
    /// and saved in turn; a reader who cancels a save stops the rest.
    async fn download(
        &self,
        files: Vec<AppDownload>,
        generation: DocumentGeneration,
    ) -> Result<Value, AppFailure> {
        download_files(
            &self.requests,
            &self.server,
            &files,
            || self.live(generation),
            |prompt| self.ask(prompt),
            save,
        )
        .await
    }
}

/// Rust only: one request of a kind at a time. While `busy`, another is refused with `refusal`
/// and asks nothing, so an app cannot stack questions behind the one the reader is answering.
async fn one_at_a_time<T>(
    busy: Signal<bool>,
    refusal: &str,
    work: impl std::future::Future<Output = Result<T, AppFailure>>,
) -> Result<T, AppFailure> {
    if busy.get_untracked() {
        return Err(AppFailure::Refused(refusal.into()));
    }
    busy.set(true);
    let result = work.await;
    let _ = busy.try_set(false);
    result
}

/// TS `downloadFile`'s order: one question for the whole request, then each file read and checked
/// before it is saved, and nothing saved for a document that is gone.
pub(super) async fn download_files<P, Asked, Saved>(
    requests: &McpAppRequests<P>,
    server: &str,
    files: &[AppDownload],
    live: impl Fn() -> bool,
    ask: impl FnOnce(String) -> Asked,
    save: impl Fn(DownloadBytes) -> Saved,
) -> Result<Value, AppFailure>
where
    P: Platform + Clone + 'static,
    Asked: std::future::Future<Output = bool>,
    Saved: std::future::Future<Output = Result<(), AppFailure>>,
{
    let live = &live;
    requests
        .approve_download(files, server, |prompt| async move {
            live() && ask(prompt).await && live()
        })
        .await?;
    let mut total = t3_client::mcp_apps::downloads::DownloadTotal::default();
    for file in files {
        let file = requests.download_bytes(file).await?;
        total.add(&file)?;
        if !live() {
            return Err(AppFailure::Refused("The app document is closed.".into()));
        }
        save(file).await?;
    }
    Ok(json!({}))
}

/// Asks where to save `file` (suggesting its safe name) and writes it there. Never opened.
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
async fn save(file: DownloadBytes) -> Result<(), AppFailure> {
    save_with(file, t3_client::mcp_apps::downloads::write_new_file).await
}

/// [`save`] with its writer (`crate::runtime::save`): the write (up to 25 MiB, then a sync) runs on
/// a blocking worker, never the UI thread. A failed write is told to the app and, as a browser's
/// download list would, to the reader.
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
async fn save_with(
    file: DownloadBytes,
    write: impl FnOnce(&std::path::Path, &[u8]) -> std::io::Result<()> + Send + 'static,
) -> Result<(), AppFailure> {
    use crate::runtime::save::SaveOutcome;
    let DownloadBytes { name, bytes, .. } = file;
    let written = match crate::runtime::save::save_bytes(name.clone(), bytes, write).await {
        SaveOutcome::Saved => return Ok(()),
        SaveOutcome::Declined => return Err(AppFailure::Refused("Declined by the user.".into())),
        SaveOutcome::Unasked(error) => return Err(AppFailure::Failed(error)),
        SaveOutcome::Failed(error) => error,
    };
    crate::ui::toast::toast_manager().add(crate::ui::toast::ToastOptions {
        variant: crate::ui::toast::Variant::Error,
        title: crate::i18n::Text::content(format!("Could not save {name}.")),
        description: Some(crate::i18n::Text::content(written.clone())),
        ..Default::default()
    });
    Err(AppFailure::Failed(written))
}

#[cfg(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))]
async fn save(_: DownloadBytes) -> Result<(), AppFailure> {
    Err(AppFailure::Refused("App downloads are unavailable.".into()))
}

fn mcp_document<P: Platform + Clone + 'static>(
    src: &str,
    row: McpAppRow,
    client: ClientRuntime<P>,
    closed: Signal<bool>,
    revision: Memo<String>,
    awaiting: Memo<bool>,
) -> AnyElement {
    let generation = GuestGeneration::default();
    let Ok(requests) = McpAppRequests::new(
        client.clone(),
        row.source,
        row.conversation,
        row.item_id,
        generation.clone(),
    ) else {
        return unavailable(format!("the {} app", row.app.server)).into_element();
    };
    let width = signal(HTML_RENDER_COLUMN_WIDTH);
    let frame_height = signal(0.0_f64);
    let definition = signal(None::<Value>);
    let display = signal(DisplayMode::Inline);
    // Full screen needs the reader's own click in the app, which only an engine that attests the
    // guest's activation can tell (TS: `navigator.userActivation` in the app's page).
    let fullscreen_supported = use_context::<super::super::GuestAvailability>()
        .is_some_and(|availability| availability.0.get_untracked().activation);
    let context = move || {
        let mode = display.get();
        let modes = if fullscreen_supported {
            json!(["inline", "fullscreen"])
        } else {
            json!(["inline"])
        };
        let dimensions = match mode {
            DisplayMode::Fullscreen => json!({"width":width.get(),"height":frame_height.get()}),
            DisplayMode::Inline => json!({"width":width.get(),"maxHeight":MCP_APP_MAX_HEIGHT}),
        };
        let mut context = json!({"theme":appearance(),"displayMode":mode.name(),"availableDisplayModes":modes,
            "styles":{"variables":mcp_app_style_variables(&theme_variables())},
            "containerDimensions":dimensions,"platform":if cfg!(target_arch = "wasm32") { "web" } else { "desktop" }});
        if let Some(tool) = definition.get() {
            context["toolInfo"] = json!({"tool":tool});
        }
        context
    };
    let sandbox = host_sandbox(row.app.csp.clone(), row.app.permissions.clone());
    let open_links = use_context::<super::super::GuestAvailability>()
        .is_some_and(|availability| availability.0.get_untracked().activation);
    let host = McpAppHost::new(
        generation.clone(),
        env!("CARGO_PKG_VERSION").into(),
        sandbox,
        context(),
    )
    .with_guest_capabilities(open_links, downloads_supported());
    let frame = AppFrame {
        generation,
        host: Rc::new(RefCell::new(host)),
        assets: client.asset_urls(),
        client,
        requests,
        session: GuestSession::new(),
        owner: TaskOwner::here(),
        server: row.app.server.clone(),
        height: signal(MCP_APP_DEFAULT_HEIGHT),
        closed,
        opening_link: signal(false),
        display,
        id: next_frame_id(),
        fullscreen_supported,
        awaiting,
        saving: signal(false),
        pin: use_context::<FullscreenPin>(),
    };
    cleanup({
        let (generation, frame) = (frame.generation.clone(), frame.clone());
        move || {
            generation.close();
            frame.show(DisplayMode::Inline);
        }
    });
    step_aside(&frame);
    effect({
        let frame = frame.clone();
        move || {
            let effects = frame.host.borrow_mut().update_host_context(context());
            frame.apply_current(effects);
        }
    });
    effect({
        let frame = frame.clone();
        move || {
            let revision = revision.get();
            let frame = frame.clone();
            watch(async move {
                if let Ok(Some((args, result))) = frame.requests.tool_call(revision).await {
                    let effects = frame.host.borrow_mut().set_tool_call(args, result);
                    frame.apply_current(effects);
                }
            });
        }
    });
    watch({
        let frame = frame.clone();
        let tool = row.app.tool.clone();
        async move {
            if let Ok(info) = frame.requests.tool_info(tool).await {
                definition.set(info.tool.flatten());
            }
        }
    });
    let height = frame.height;
    let title = format!("{} app", row.app.server);
    let stopped = frame.session.stopped;
    let permissions = row.app.allow_attribute();
    let inline_class = if row.app.prefers_border {
        "w-full rounded-lg border border-border"
    } else {
        "w-full"
    };
    let server = row.app.server.clone();
    let chrome = {
        let frame = frame.clone();
        dynamic(move || {
            (display.get() == DisplayMode::Fullscreen).then(|| {
                untracked(|| fullscreen_chrome(server.clone(), frame.clone()).into_element())
            })
        })
    };
    let src = src.to_owned();
    // TS keeps the inline row's height while the app is full screen, so the timeline does not jump,
    // and moves the same frame to the top layer, so the app does not reload.
    let fullscreen = move || display.get() == DisplayMode::Fullscreen;
    view()
        .h(move || px(height.get() as f32))
        .app_class(tw("w-full"))
        .child(
            view()
                .app_class(move || {
                    Some(tw(if fullscreen() {
                        "fixed inset-0 z-50 flex flex-col bg-background"
                    } else {
                        inline_class
                    }))
                })
                .child(chrome)
                .child(dynamic(move || {
                    if stopped.get() {
                        return unavailable(title.clone()).into_element();
                    }
                    // As an agent's page: no guest before the platform has said how guests share credentials.
                    if !super::super::guest_ready() {
                        return view().into_element();
                    }
                    untracked(|| {
                        let frame = frame.clone();
                        guest_view(&frame.session, &src, &title, &permissions)
                            .h(move || {
                                px(if fullscreen() {
                                    (window().height.0 - FULLSCREEN_CHROME_HEIGHT).max(0.0)
                                } else {
                                    height.get() as f32
                                })
                            })
                            .on_layout(move |bounds: &Bounds<Points>| {
                                if bounds.size.width.0 > 0.0 {
                                    width.set(f64::from(bounds.size.width.0));
                                    frame_height.set(f64::from(bounds.size.height.0));
                                }
                            })
                            .on_event(move |event: &GuestEvent| frame.receive(event))
                            .into_element()
                    })
                })),
        )
        .into_element()
}

/// TS: the app steps aside whenever the conversation starts waiting for the reader, and a
/// full-screen app is never over a confirmation (TS's popover sits under the modal dialog).
fn step_aside<P: Platform + Clone + 'static>(frame: &AppFrame<P>) {
    let frame = frame.clone();
    let confirming = crate::ui::confirm::confirm_dialog_activity();
    effect(move || {
        if frame.awaiting.get() || confirming.get() {
            untracked(|| frame.show(DisplayMode::Inline));
        }
    });
}

/// TS ChatView's `awaitingUser` for a row's conversation: its projection's pending approvals and
/// questions, and a question only the thread's shell reports (a secret request).
pub(crate) fn reader_awaited(
    projection: Memo<
        Option<crate::runtime::Shared<t3_client::state::sharing::SharedThreadProjection>>,
    >,
    shell: Memo<
        Option<t3_contracts::orchestration_v2::OrchestrationV2PendingRuntimeRequestSummary>,
    >,
) -> Memo<bool> {
    computed(move || {
        let source =
            projection.with(|projection| projection.as_ref().map(|shared| shared.0.source()));
        shell.with(|shell| {
            t3_client::thread_views::requests::awaiting_user(
                source
                    .as_ref()
                    .map_or(&[][..], |source| &source.runtime_requests),
                source.as_ref().map_or(&[][..], |source| &source.turn_items),
                shell.as_ref(),
            )
        })
    })
}

/// The `h-10` bar above a full-screen app: drawn by the app, above the guest's own area, so a page
/// can neither cover nor imitate it.
const FULLSCREEN_CHROME_HEIGHT: f32 = 40.0;

/// TS McpAppFrame's full-screen chrome: the server's name and the way back.
fn fullscreen_chrome<P: Platform + Clone + 'static>(
    server: String,
    frame: AppFrame<P>,
) -> impl IntoElement {
    let exit = frame.clone();
    view()
        .role(AccessibilityRole::Toolbar)
        .app_class(tw(
            "h-10 shrink-0 flex-row items-center justify-between border-b border-border px-3 text-sm",
        ))
        .on_key_down(move |event: &nsh_core::KeyEvent| {
            // TS: Escape light-dismisses the popover.
            if event.key.as_ref() == "Escape" {
                frame.show(DisplayMode::Inline);
            }
        })
        .child(text(SharedString::from(server)).app_class(tw("truncate")))
        .child(button(
            ButtonContent::Icon {
                icon: Icon::Minimize2,
                label: t("Exit full screen"),
            },
            ButtonVariant::Ghost,
            ButtonSize::IconSm,
            || false,
            move || exit.show(DisplayMode::Inline),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use std::cell::Cell;
    use std::rc::Rc;
    use t3_client::{
        ClientStore,
        composition::Spawner,
        testing::environment,
        types::{EnvironmentId, ThreadId, ThreadKey},
    };
    use t3_contracts::{base_schemas::TurnItemId, orchestration_v2::OrchestrationV2CreationSource};

    fn frame() -> AppFrame<impl Platform + Clone + 'static> {
        let owner = TaskOwner::here();
        let spawner: Spawner = Rc::new(move |future| owner.spawn(future));
        let server = environment::FakeEnvironment::new("env", spawner.clone());
        let client = ClientRuntime::new(
            server.platform(),
            ClientStore::default(),
            OrchestrationV2CreationSource::Web,
            spawner,
        );
        let thread = ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("thread".into()),
        };
        let generation = GuestGeneration::default();
        let requests = McpAppRequests::new(
            client.clone(),
            thread.clone(),
            thread,
            TurnItemId("item".into()),
            generation.clone(),
        )
        .expect("one environment");
        AppFrame {
            host: Rc::new(RefCell::new(
                McpAppHost::new(generation.clone(), "test".into(), json!({}), json!({}))
                    .with_guest_capabilities(false, false),
            )),
            generation,
            assets: client.asset_urls(),
            client,
            requests,
            session: GuestSession::new(),
            owner,
            server: "weather".into(),
            height: signal(MCP_APP_DEFAULT_HEIGHT),
            closed: signal(false),
            opening_link: signal(false),
            display: signal(DisplayMode::Inline),
            id: next_frame_id(),
            fullscreen_supported: true,
            awaiting: computed(|| false),
            saving: signal(false),
            pin: use_context::<FullscreenPin>(),
        }
    }

    #[test]
    fn the_sandbox_capability_does_not_offer_frames_the_asset_route_refuses() {
        let csp = json!({"connectDomains":["https://api.example"],"frameDomains":["https://embed.example"],
            "baseUriDomains":["https://base.example"]});
        let permissions = json!({"camera":{}});
        assert_eq!(
            host_sandbox(Some(csp), Some(permissions.clone())),
            json!({"csp":{"connectDomains":["https://api.example"],"baseUriDomains":["https://base.example"]},
                "permissions":permissions})
        );
        assert_eq!(host_sandbox(Some(json!("nope")), None), json!({}));
        assert_eq!(host_sandbox(None, None), json!({}));
    }

    // The host closes its generation before it reports `Disposed`; the frame must still show that
    // it was closed, whether the teardown ended before or after the app initialised.
    #[component]
    fn Teardown() -> impl IntoElement {
        let first = DocumentGeneration::from_raw(1);

        let before_init = frame();
        assert!(before_init.session.bind(first));
        let effects = before_init.host.borrow_mut().teardown(0);
        assert_eq!(effects, vec![AppEffect::Disposed]);
        before_init.apply(effects, first, false);
        assert!(
            before_init.closed.get_untracked(),
            "closed before initialize"
        );

        let after_init = frame();
        assert!(after_init.session.bind(first));
        let receive = |data: Value| {
            let effects = after_init.host.borrow_mut().receive_json(
                &after_init.generation,
                0,
                &data.to_string(),
            );
            after_init.apply(effects, first, false);
        };
        receive(json!({"jsonrpc":"2.0","id":1,"method":"ui/initialize","params":{}}));
        receive(json!({"jsonrpc":"2.0","method":"ui/notifications/initialized"}));
        let effects = after_init.host.borrow_mut().teardown(0);
        let [AppEffect::Post(request)] = effects.as_slice() else {
            panic!("teardown asks the app to clean up first: {effects:?}");
        };
        let id = request["id"].clone();
        after_init.apply(effects, first, false);
        assert!(
            !after_init.closed.get_untracked(),
            "waiting for the app to answer"
        );
        receive(json!({"jsonrpc":"2.0","id":id,"result":{}}));
        assert!(
            after_init.closed.get_untracked(),
            "closed after the app answered teardown"
        );
        text(SharedString::from("Teardown finished"))
    }

    #[test]
    fn cooperative_teardown_marks_the_frame_closed() {
        let mut registry = Registry::new();
        registry.register::<Teardown>();
        let mut app = Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<Teardown>())
        })
        .expect("teardown probe starts");
        app.wait_for("text:Teardown finished")
            .expect("assertions passed");
    }

    fn start<C: Component<Props: Default> + 'static>() -> Headless {
        let mut registry = Registry::new();
        registry.register::<C>();
        Headless::start(EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<C>())
        })
        .expect("probe starts")
    }

    #[component]
    fn FullScreenGate() -> impl IntoElement {
        let a = frame();
        let b = frame();
        // Without the reader's own click in the app, it stays inline.
        assert_eq!(
            a.request_display_mode("fullscreen", false),
            DisplayMode::Inline
        );
        assert_eq!(
            a.request_display_mode("fullscreen", true),
            DisplayMode::Fullscreen
        );
        assert_eq!(a.display.get_untracked(), DisplayMode::Fullscreen);
        // One app at a time.
        assert_eq!(
            b.request_display_mode("fullscreen", true),
            DisplayMode::Inline
        );
        // A mode T3 does not offer keeps the current one.
        assert_eq!(a.request_display_mode("pip", true), DisplayMode::Fullscreen);
        assert_eq!(a.request_display_mode("inline", false), DisplayMode::Inline);
        assert_eq!(
            b.request_display_mode("fullscreen", true),
            DisplayMode::Fullscreen
        );
        b.show(DisplayMode::Inline);
        // A conversation waiting for the reader keeps every app inline.
        let waiting = AppFrame {
            awaiting: computed(|| true),
            ..frame()
        };
        assert_eq!(
            waiting.request_display_mode("fullscreen", true),
            DisplayMode::Inline
        );
        // An engine that cannot attest activation offers no full screen.
        let unattested = AppFrame {
            fullscreen_supported: false,
            ..frame()
        };
        assert_eq!(
            unattested.request_display_mode("fullscreen", true),
            DisplayMode::Inline
        );
        text(SharedString::from("Full screen gate finished"))
    }

    #[test]
    fn full_screen_needs_the_readers_click_and_shows_one_app_at_a_time() {
        let mut app = start::<FullScreenGate>();
        app.wait_for("text:Full screen gate finished")
            .expect("gate assertions passed");
    }

    #[component]
    fn FullScreenPinned() -> impl IntoElement {
        let pin = FullscreenPin::provide();
        let waiting = signal(false);
        let a = AppFrame {
            awaiting: computed(move || waiting.get()),
            ..frame()
        };
        step_aside(&a);
        let b = frame();
        let mounted = signal(false);
        let (unclicked, clicked) = (a.clone(), a.clone());
        let control = |label: &'static str, action: Box<dyn Fn()>| {
            button(
                ButtonContent::Label(label.into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                action,
            )
        };
        view()
            .child(control(
                "Unclicked",
                Box::new(move || {
                    unclicked.request_display_mode("fullscreen", false);
                }),
            ))
            .child(control(
                "Clicked",
                Box::new(move || {
                    clicked.request_display_mode("fullscreen", true);
                }),
            ))
            .child(control(
                "Other inline",
                Box::new(move || b.show(DisplayMode::Inline)),
            ))
            .child(control("Wait", Box::new(move || waiting.set(true))))
            .child(control(
                "Toggle row",
                Box::new(move || mounted.update(|mounted| *mounted = !*mounted)),
            ))
            .child(when(mounted, || {
                // A row whose app is full screen when the list drops it.
                let c = frame();
                c.request_display_mode("fullscreen", true);
                cleanup(move || c.show(DisplayMode::Inline));
                text("row")
            }))
            .child(text(move || format!("pinned {}", pin.held())))
    }

    #[test]
    fn only_a_full_screen_app_pins_the_timeline_and_every_way_out_releases_it() {
        let mut app = start::<FullScreenPinned>();
        app.wait_for("pinned false").expect("unpinned");
        app.press("role:button[Unclicked]").expect("request");
        app.wait(std::time::Duration::from_millis(50))
            .expect("settle");
        assert!(app.screen().shows("pinned false"), "an app pinned itself");
        app.press("role:button[Clicked]").expect("request");
        app.wait_for("pinned true").expect("pinned");
        // Another app going inline leaves this one's pin.
        app.press("role:button[Other inline]").expect("inline");
        app.wait(std::time::Duration::from_millis(50))
            .expect("settle");
        assert!(app.screen().shows("pinned true"));
        // Stepping aside for the reader releases it.
        app.press("role:button[Wait]").expect("awaited");
        app.wait_for("pinned false").expect("released");
        // So does the row leaving while full screen.
        app.press("role:button[Toggle row]").expect("mount");
        app.wait_for("pinned true").expect("pinned by the row");
        app.press("role:button[Toggle row]").expect("unmount");
        app.wait_for("pinned false").expect("released with the row");
    }

    #[component]
    fn FullScreenTimeline() -> impl IntoElement {
        use crate::runtime::{Rt, Shared, backend::Unavailable, host::Choice};
        use crate::screens::thread::blocks::list::{BlockListOptions, messages_timeline};
        use crate::screens::thread::timeline::TimelineServices;
        use crate::state::nav::{Navigator, Route};
        use t3_client::thread_views::messages_timeline::{
            MessagesTimelineRowsInput, derive_messages_timeline_rows,
        };

        crate::theme::install(&Default::default());
        provide_context(Rt::new(
            ClientStore::default(),
            Rc::new(Unavailable("fixture".into())),
            Choice::Demo,
        ));
        provide_context(Navigator::new(Route::Home));

        let count = signal(24);
        let rows = computed(move || {
            let timeline_entries = (0..count.get())
                .map(|index| {
                    let id = format!("message-{index}");
                    Rc::new(
                        serde_json::from_value(json!({
                            "id": id, "kind": "message", "createdAt": "2026-11-14T12:00:00Z",
                            "message": {
                                "id": id, "role": "user", "text": format!("Message {index}"),
                                "streaming": false, "runId": null, "createdAt": "2026-11-14T12:00:00Z",
                                "updatedAt": "2026-11-14T12:00:00Z"
                            }
                        }))
                        .expect("timeline entry"),
                    )
                })
                .collect();
            Shared(Rc::new(derive_messages_timeline_rows(
                &MessagesTimelineRowsInput {
                    timeline_entries,
                    ..Default::default()
                },
            )))
        });
        let services = TimelineServices::new(ThreadKey {
            environment: EnvironmentId("env".into()),
            thread: ThreadId("fullscreen-timeline".into()),
        });
        let list = messages_timeline(rows, BlockListOptions::new(&services));
        let app = frame();
        let pin = app.pin.expect("messages_timeline provides the app's pin");
        let control = |label: &'static str, press: Box<dyn Fn()>| {
            nsh_base::button()
                .accessibility_label(Some(label.into()))
                .on_press(press)
                .child(text(label))
        };
        view()
            .w_full()
            .h_full()
            .child(
                view()
                    .flex()
                    .child(control(
                        "Add message",
                        Box::new(move || {
                            count.update(|count| *count += 1);
                        }),
                    ))
                    .child(control(
                        "Toggle full screen",
                        Box::new(move || {
                            let mode = if pin.held() { "inline" } else { "fullscreen" };
                            app.request_display_mode(mode, true);
                        }),
                    )),
            )
            .child(text(move || format!("pinned {}", pin.held())))
            .child(list)
    }

    #[test]
    fn messages_timeline_follows_appended_messages_only_while_the_app_is_inline() {
        fn message_y(app: &Headless, text: &str) -> f32 {
            app.screen()
                .layout_nodes()
                .iter()
                .find(|node| {
                    node.text
                        .as_ref()
                        .is_some_and(|node| node.text.text == text)
                })
                .expect(text)
                .bounds
                .origin
                .y
                .0
        }

        let mut app = start::<FullScreenTimeline>();
        app.wait_for("text:Message 23")
            .expect("starts at the latest message");
        assert!(app.settle());
        let before = message_y(&app, "Message 23");

        app.press("role:button[Add message]")
            .expect("append while inline");
        app.wait_for("text:Message 24")
            .expect("the appended message");
        assert!(app.settle());
        assert!(
            message_y(&app, "Message 23") < before - 1.0,
            "messages_timeline must scroll to follow the new message while inline"
        );

        app.press("role:button[Toggle full screen]")
            .expect("show app");
        app.wait_for("text:pinned true")
            .expect("app holds the list");
        let before = message_y(&app, "Message 24");
        app.press("role:button[Add message]")
            .expect("append under the app");
        assert!(app.settle());
        assert!(
            (message_y(&app, "Message 24") - before).abs() <= 1.0,
            "messages_timeline must stay put under the full-screen app"
        );

        app.press("role:button[Toggle full screen]")
            .expect("app goes inline");
        app.wait_for("text:pinned false")
            .expect("app releases the list");
        app.scroll("id:timeline", px(4000.0))
            .expect("return to the end");
        app.wait_for("text:Message 25").expect("the held message");
        assert!(app.settle());
        let before = message_y(&app, "Message 25");
        app.press("role:button[Add message]")
            .expect("append after release");
        app.wait_for("text:Message 26").expect("the latest message");
        assert!(app.settle());
        assert!(
            message_y(&app, "Message 25") < before - 1.0,
            "follow resumes"
        );
    }

    #[component]
    fn FullScreenUnderQuestion() -> impl IntoElement {
        let app = frame();
        let mode = app.display;
        view()
            .child(crate::ui::confirm::confirm_dialog_host())
            .child(button(
                ButtonContent::Label("Ask".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                || {
                    let _ = crate::ui::confirm::request_confirm_dialog("Delete the thread?", None);
                },
            ))
            .child(button(
                ButtonContent::Label("Request full screen".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                move || {
                    app.request_display_mode("fullscreen", true);
                },
            ))
            .child(text(move || format!("mode {:?}", mode.get())))
    }

    #[test]
    fn an_open_confirmation_keeps_an_app_from_covering_it() {
        let mut app = start::<FullScreenUnderQuestion>();
        app.wait_for("mode Inline").expect("inline");
        app.press("role:button[Ask]").expect("ask");
        app.wait_for("Delete the thread?").expect("the question");
        app.press("role:button[Request full screen]")
            .expect("request");
        app.wait(std::time::Duration::from_millis(100))
            .expect("settle");
        assert!(app.screen().shows("mode Inline"), "covered the question");
    }

    #[component]
    fn QuestionOverFullScreen() -> impl IntoElement {
        let app = frame();
        step_aside(&app);
        let mode = app.display;
        let enter = app.clone();
        view()
            .child(crate::ui::confirm::confirm_dialog_host())
            .child(button(
                ButtonContent::Label("Enter".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                move || enter.show(DisplayMode::Fullscreen),
            ))
            .child(button(
                ButtonContent::Label("Ask".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                || {
                    let _ = crate::ui::confirm::request_confirm_dialog("Delete the thread?", None);
                },
            ))
            .child(text(move || format!("mode {:?}", mode.get())))
    }

    #[test]
    fn a_confirmation_asked_over_a_full_screen_app_sends_it_inline() {
        let mut app = start::<QuestionOverFullScreen>();
        app.wait_for("mode Inline").expect("inline");
        app.press("role:button[Enter]").expect("enter");
        app.wait_for("mode Fullscreen").expect("full screen");
        app.press("role:button[Ask]").expect("ask");
        app.wait_for("Delete the thread?").expect("the question");
        app.wait_for("mode Inline").expect("stepped aside");
    }

    #[component]
    fn AwaitedReader() -> impl IntoElement {
        let mut source: t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection =
            serde_json::from_str(
                include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../fixtures/samples/OrchestrationV2ThreadProjection.jsonl"
                ))
                .lines()
                .next()
                .expect("canonical projection"),
            )
            .expect("projection");
        source.runtime_requests = vec![serde_json::from_value(json!({
            "id":"question","nodeId":"node","providerTurnId":null,"nativeRequestRef":null,
            "kind":"user_input","status":"pending","responseCapability":{"type":"live","providerSessionId":"session"},
            "createdAt":"2026-11-14T12:00:00Z","resolvedAt":null
        }))
        .expect("request")];
        source.turn_items = serde_json::from_value(json!([{"type":"user_input_request","id":"item","threadId":"t","runId":null,
            "nodeId":"node","providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"running","title":null,
            "startedAt":null,"completedAt":null,"updatedAt":"2026-11-14T12:00:00Z","requestId":"question","questions":[{"id":"scope","header":"Scope","question":"Which scope?","options":[]}]}]))
        .expect("question");
        let shared = |source: &t3_contracts::orchestration_v2::OrchestrationV2ThreadProjection| {
            Some(crate::runtime::Shared(Rc::new(
                t3_client::state::sharing::SharedThreadProjection::update(
                    Rc::new(source.clone()),
                    None,
                ),
            )))
        };
        let input = signal(shared(&source));
        let shell = signal(None);
        let awaited = reader_awaited(computed(move || input.get()), computed(move || shell.get()));
        let mut seen = vec![awaited.get_untracked()];
        source.runtime_requests.clear();
        input.set(shared(&source));
        seen.push(awaited.get_untracked());
        // A secret request: only the thread's shell knows of it.
        shell.set(Some(
            serde_json::from_value(
                json!({"id":"secret","kind":"user_input","createdAt":"2026-11-14T12:00:00Z"}),
            )
            .expect("summary"),
        ));
        seen.push(awaited.get_untracked());
        text(SharedString::from(format!("awaited {seen:?}")))
    }

    #[test]
    fn a_question_for_the_reader_keeps_apps_inline_as_an_approval_does() {
        let mut app = start::<AwaitedReader>();
        app.wait_for("text:awaited [true, false, true]")
            .expect("a question and a secret request wait for the reader");
    }

    static OFF_UI_THREAD: std::sync::Mutex<Vec<bool>> = std::sync::Mutex::new(Vec::new());

    #[component]
    fn SaveFile() -> impl IntoElement {
        let ui = std::thread::current().id();
        let outcome = signal(String::new());
        let owner = TaskOwner::here();
        crate::ui::toast::toast_provider(
            view()
                .w_full()
                .h_full()
                .child(button(
                    ButtonContent::Label("Save".into()),
                    ButtonVariant::Ghost,
                    ButtonSize::Xs,
                    || false,
                    move || {
                        owner.spawn(async move {
                            let file = DownloadBytes {
                                name: "a.txt".into(),
                                mime_type: "text/plain".into(),
                                bytes: b"saved".to_vec(),
                            };
                            let result = save_with(file, move |path, bytes| {
                                OFF_UI_THREAD
                                    .lock()
                                    .expect("log")
                                    .push(std::thread::current().id() != ui);
                                t3_client::mcp_apps::downloads::write_new_file(path, bytes)
                            })
                            .await;
                            outcome.set(match result {
                                Ok(()) => "saved".into(),
                                Err(AppFailure::Refused(message)) => format!("refused: {message}"),
                                Err(AppFailure::Failed(_)) => "failed".into(),
                            });
                        });
                    },
                ))
                .child(text(move || outcome.get())),
            crate::ui::toast::Position::TopRight,
        )
    }

    fn save_folder(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("t3-mcp-save-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("folder");
        dir
    }

    #[test]
    fn a_chosen_file_is_written_off_the_ui_thread() {
        let dir = save_folder("ok");
        let mut app = start::<SaveFile>();
        app.wait_for("role:button[Save]").expect("mounted");
        app.on_pick_save_path(Some(dir.join("a.txt")))
            .expect("fake dialog");
        app.press("role:button[Save]").expect("save");
        app.wait_for("text:saved").expect("saved");
        assert_eq!(std::fs::read(dir.join("a.txt")).expect("file"), b"saved");
        // The failing save's test writes here too: every write was off the UI thread.
        let log = OFF_UI_THREAD.lock().expect("log").clone();
        assert!(!log.is_empty() && log.iter().all(|off| *off), "{log:?}");
        app.on_pick_save_path(None).expect("fake dialog");
        app.press("role:button[Save]").expect("save");
        app.wait_for("text:refused: Declined by the user.")
            .expect("cancelled");
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn a_failed_save_says_so_in_a_toast() {
        let dir = save_folder("fail");
        // A folder with something in it where the file would go: the rename fails.
        std::fs::create_dir(dir.join("a.txt")).expect("taken");
        std::fs::write(dir.join("a.txt").join("x"), b"x").expect("not empty");
        let mut app = start::<SaveFile>();
        app.wait_for("role:button[Save]").expect("mounted");
        app.on_pick_save_path(Some(dir.join("a.txt")))
            .expect("fake dialog");
        app.press("role:button[Save]").expect("save");
        app.wait_for("text:failed").expect("the app hears it");
        app.wait_for("text:Could not save a.txt.")
            .expect("the reader hears it");
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[component]
    fn FullScreenChrome() -> impl IntoElement {
        let waiting = signal(false);
        let app = AppFrame {
            awaiting: computed(move || waiting.get()),
            ..frame()
        };
        step_aside(&app);
        let mode = app.display;
        let enter = app.clone();
        view()
            .child(button(
                ButtonContent::Label("Enter".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                move || enter.show(DisplayMode::Fullscreen),
            ))
            .child(button(
                ButtonContent::Label("Wait for the reader".into()),
                ButtonVariant::Ghost,
                ButtonSize::Xs,
                || false,
                move || waiting.set(true),
            ))
            .child(fullscreen_chrome("weather".into(), app))
            .child(text(move || format!("mode {:?}", mode.get())))
    }

    #[test]
    fn a_full_screen_app_always_has_the_hosts_way_out() {
        let mut app = start::<FullScreenChrome>();
        app.wait_for("weather").expect("the server's name");
        app.press("role:button[Enter]").expect("enter");
        app.wait_for("mode Fullscreen").expect("full screen");
        app.press("role:button[Exit full screen]").expect("exit");
        app.wait_for("mode Inline").expect("inline again");
        app.press("role:button[Enter]").expect("enter again");
        app.wait_for("mode Fullscreen").expect("full screen");
        app.press("role:button[Wait for the reader]")
            .expect("approval");
        app.wait_for("mode Inline").expect("stepped aside");
    }

    #[component]
    fn OneDownloadAtATime() -> impl IntoElement {
        let busy = signal(false);
        let outcome = signal(String::new());
        TaskOwner::here().spawn(async move {
            const REFUSAL: &str = "A download is already awaiting confirmation.";
            let (release, wait) = futures::channel::oneshot::channel::<()>();
            // The first is still being asked when the second comes.
            let first = one_at_a_time(busy, REFUSAL, async {
                let _ = wait.await;
                Ok("first")
            });
            let second = async {
                let second = one_at_a_time(busy, REFUSAL, async { Ok("second") }).await;
                let _ = release.send(());
                second
            };
            let (first, second) = futures::join!(first, second);
            // Once the first is answered, the next is asked again.
            let third = one_at_a_time(busy, REFUSAL, async { Ok("third") }).await;
            outcome.set(format!("{first:?}, {second:?}, {third:?}"));
        });
        text(move || outcome.get())
    }

    #[test]
    fn a_second_download_is_refused_while_the_first_is_asked() {
        let mut app = start::<OneDownloadAtATime>();
        app.wait_for(
            "text:Ok(\"first\"), Err(Refused(\"A download is already awaiting confirmation.\")), Ok(\"third\")",
        )
        .expect("one at a time");
    }

    #[test]
    fn escape_from_the_hosts_bar_leaves_full_screen() {
        // Linux: the simulated backend whose keys reach the focused view.
        let mut registry = Registry::new();
        registry.register::<FullScreenChrome>();
        let mut config = EngineConfig {
            ui_sets: vec![registry],
            ..EngineConfig::new(Root::of::<FullScreenChrome>())
        };
        config.environment.os = nsh_core::platform::Os::Linux;
        let mut app = Headless::start(config).expect("probe starts");
        app.wait_for("weather").expect("the server's name");
        app.press("role:button[Enter]").expect("enter");
        app.wait_for("mode Fullscreen").expect("full screen");
        // Enter, then Wait for the reader, then the bar's own button.
        for _ in 0..3 {
            app.press_key("tab").expect("tab");
        }
        app.press_key("escape").expect("escape");
        app.wait_for("mode Inline").expect("inline again");
    }

    fn embedded(name: &str, bytes: &[u8]) -> AppDownload {
        AppDownload::Embedded {
            name: name.into(),
            mime_type: "text/plain".into(),
            bytes: bytes.to_vec(),
        }
    }

    #[component]
    fn DownloadTotalCap() -> impl IntoElement {
        let app = frame();
        let outcome = signal(String::new());
        TaskOwner::here().spawn(async move {
            let whole = vec![0_u8; t3_client::thread_views::embedded_content::MAX_DOWNLOAD_BYTES];
            let files = (0..5)
                .map(|n| embedded(&format!("part{n}.bin"), &whole))
                .collect::<Vec<_>>();
            drop(whole);
            let saved = Rc::new(Cell::new(0));
            let count = saved.clone();
            let result = download_files(
                &app.requests,
                "weather",
                &files,
                || true,
                |_| futures::future::ready(true),
                move |_: DownloadBytes| {
                    count.set(count.get() + 1);
                    futures::future::ready(Ok(()))
                },
            )
            .await;
            outcome.set(format!("saved {}, then {result:?}", saved.get()));
        });
        text(move || outcome.get())
    }

    #[test]
    fn one_request_saves_four_whole_files_at_most() {
        let mut app = start::<DownloadTotalCap>();
        app.wait_for("text:saved 4, then Err(Refused(\"Too much to save at once.\"))")
            .expect("the fifth is refused");
    }

    #[component]
    fn DownloadOrder() -> impl IntoElement {
        let app = frame();
        let done = signal(false);
        TaskOwner::here().spawn(async move {
            let saved = Rc::new(RefCell::new(Vec::<String>::new()));
            let asked = Rc::new(RefCell::new(Vec::<String>::new()));
            let files = vec![
                embedded("a.txt", b"one"),
                embedded("../b.txt", b"two"),
                embedded("c.txt", b"three"),
            ];
            // The reader cancels the second save: the third is never asked for.
            let (record, prompts) = (saved.clone(), asked.clone());
            let cancelled = download_files(
                &app.requests,
                "weather",
                &files,
                || true,
                move |prompt| {
                    prompts.borrow_mut().push(prompt);
                    futures::future::ready(true)
                },
                move |file: DownloadBytes| {
                    record.borrow_mut().push(file.name.clone());
                    futures::future::ready(if file.name == "-b.txt" {
                        Err(AppFailure::Refused("Declined by the user.".into()))
                    } else {
                        Ok(())
                    })
                },
            )
            .await;
            assert_eq!(
                cancelled,
                Err(AppFailure::Refused("Declined by the user.".into()))
            );
            assert_eq!(*asked.borrow(), ["Save a.txt, -b.txt, c.txt from weather?"]);
            assert_eq!(*saved.borrow(), ["a.txt", "-b.txt"]);

            // Declined: nothing saved.
            saved.borrow_mut().clear();
            let record = saved.clone();
            let declined = download_files(
                &app.requests,
                "weather",
                &files,
                || true,
                |_| futures::future::ready(false),
                move |file: DownloadBytes| {
                    record.borrow_mut().push(file.name);
                    futures::future::ready(Ok(()))
                },
            )
            .await;
            assert_eq!(
                declined,
                Err(AppFailure::Refused("Declined by the user.".into()))
            );
            assert!(saved.borrow().is_empty());

            // The document went away after the answer: nothing saved.
            let checks = Rc::new(Cell::new(0));
            let (counted, record) = (checks.clone(), saved.clone());
            let gone = download_files(
                &app.requests,
                "weather",
                &files,
                move || {
                    counted.set(counted.get() + 1);
                    counted.get() <= 2
                },
                |_| futures::future::ready(true),
                move |file: DownloadBytes| {
                    record.borrow_mut().push(file.name);
                    futures::future::ready(Ok(()))
                },
            )
            .await;
            assert_eq!(
                gone,
                Err(AppFailure::Refused("The app document is closed.".into()))
            );
            assert!(saved.borrow().is_empty());

            // A file over 25 MiB is refused before it is saved.
            let big = vec![embedded(
                "big.bin",
                &vec![0; t3_client::thread_views::embedded_content::MAX_DOWNLOAD_BYTES + 1],
            )];
            let record = saved.clone();
            let large = download_files(
                &app.requests,
                "weather",
                &big,
                || true,
                |_| futures::future::ready(true),
                move |file: DownloadBytes| {
                    record.borrow_mut().push(file.name);
                    futures::future::ready(Ok(()))
                },
            )
            .await;
            assert_eq!(
                large,
                Err(AppFailure::Refused("big.bin is too large to save.".into()))
            );
            assert!(saved.borrow().is_empty());
            done.set(true);
        });
        text(move || {
            if done.get() {
                "Downloads finished"
            } else {
                "Downloading"
            }
        })
    }

    #[test]
    fn an_app_download_is_asked_once_and_saved_file_by_file() {
        let mut app = start::<DownloadOrder>();
        app.wait_for("text:Downloads finished")
            .expect("download assertions passed");
    }
}
