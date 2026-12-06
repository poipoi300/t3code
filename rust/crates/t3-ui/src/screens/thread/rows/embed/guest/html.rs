use std::rc::Rc;

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::view_logic::shell::shortcuts::DispatchEvent;
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    thread_views::{
        embedded_content::{
            HTML_RENDER_COLUMN_WIDTH, HtmlRenderReference, LoadedHtmlRender,
            read_html_render_content_height,
        },
        html_render_controls::{
            HTML_RENDER_MAX_ZOOM, HTML_RENDER_MIN_ZOOM, HtmlRenderImageRequest, HtmlRenderKeyDown,
            HtmlRenderShortcuts, html_render_zoom_label, html_render_zoom_message,
            read_html_render_image_request, read_html_render_key_down, step_html_render_zoom,
            zoomed_html_render_frame_height,
        },
    },
    types::EnvironmentId,
};
use t3_contracts::keybindings::ResolvedKeybindingRule;

use crate::{
    i18n::{Text, t},
    keys::bindings::{Keybindings, shortcut_platform},
    runtime::tasks::{TaskOwner, watch},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            DialogState, PopupOptions, Variant, dialog, dialog_close_with_ref, dialog_popup,
            dialog_title,
        },
        icon::Icon,
        toast::{ToastOptions, toast_manager},
    },
};

use super::super::HtmlRenderRow;
use super::{
    GuestChannelKind, GuestEvent, GuestGeneration, GuestSession, appearance, ask, guest_view,
    image::page_image_dialog, theme_variables, unavailable, using_frame,
};

type LinkCheck = std::rc::Rc<dyn Fn(&str) -> Option<String>>;
type LinkOpen = std::rc::Rc<dyn Fn(String) -> futures::future::LocalBoxFuture<'static, bool>>;

/// How a page may open a web link: the policy that says whether an address may open, and the
/// opener. The owner's thread uses its client's; a guest page uses the plain web policy.
#[derive(Clone)]
pub(crate) struct PageLinks {
    check: LinkCheck,
    open: LinkOpen,
}

impl PageLinks {
    fn of<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        let (checking, opening) = (client.clone(), client.clone());
        Self {
            check: std::rc::Rc::new(move |raw| checking.external_link(raw)),
            open: std::rc::Rc::new(move |url| {
                let opening = opening.clone();
                Box::pin(async move { opening.open_external_url(url).await.is_ok() })
            }),
        }
    }

    /// Web links only, opened outside the app after the reader says yes.
    pub(crate) fn web(opener: crate::runtime::services::links::LinkOpener) -> Self {
        let checking = opener.clone();
        Self {
            check: std::rc::Rc::new(move |raw| checking.checked(raw)),
            open: std::rc::Rc::new(move |url| {
                opener.open(url);
                Box::pin(async { true })
            }),
        }
    }
}

/// What the frame of a page in a thread can do besides showing it: TS `HtmlRenderDocument` replays
/// the reader's app shortcuts and opens the page's images, and `HtmlRenderDialog` zooms. A shared
/// guest page (`GuestHtmlRender`) has none of these.
#[derive(Clone, Default)]
pub(crate) struct PageControls {
    zoom: Option<Signal<f64>>,
    shortcuts: Option<ShortcutReplay>,
    images: bool,
}

impl PageControls {
    fn thread<P: Platform + Clone + 'static>(
        client: &ClientRuntime<P>,
        environment: &EnvironmentId,
    ) -> Self {
        Self {
            zoom: None,
            shortcuts: ShortcutReplay::of(client, environment.clone()),
            images: true,
        }
    }
}

type EnvironmentBindings = Rc<dyn Fn() -> Vec<ResolvedKeybindingRule>>;

/// The app's shortcuts a page may replay (TS: the frame re-dispatches the reader's key; here the
/// key must resolve to a command the policy allows, and then goes through the app's key dispatch).
#[derive(Clone)]
pub(super) struct ShortcutReplay {
    keys: Keybindings,
    environment: EnvironmentBindings,
}

impl ShortcutReplay {
    fn of<P: Platform + Clone + 'static>(
        client: &ClientRuntime<P>,
        environment: EnvironmentId,
    ) -> Option<Self> {
        let keys = use_context::<Keybindings>()?;
        let store = client.store().clone();
        Some(Self::new(
            keys,
            Rc::new(move || {
                store
                    .snapshot()
                    .environments
                    .get(&environment)
                    .and_then(|state| state.config.as_ref())
                    .map(|config| config.keybindings.0.clone())
                    .unwrap_or_default()
            }),
        ))
    }

    pub(super) fn new(keys: Keybindings, environment: EnvironmentBindings) -> Self {
        Self { keys, environment }
    }

    /// The page's list: tracked, so a change of the app's bindings tells the page again.
    fn policy(&self) -> HtmlRenderShortcuts {
        let environment = (self.environment)();
        self.keys
            .rules
            .with(|rules| HtmlRenderShortcuts::new(rules, &environment, shortcut_platform()))
    }

    /// Replays the reader's key if the page may run what it names (TS `isShortcut`, then the key
    /// re-dispatched on the frame): it goes through the app's own key dispatch, so a binding being
    /// recorded takes it and a command that ignores held keys ignores it. A confirmation holds the
    /// focus a page's key needs (TS: the frame must be the focused element), so it runs nothing.
    fn replay(&self, key: &HtmlRenderKeyDown) -> bool {
        untracked(|| {
            if crate::ui::confirm::is_confirm_dialog_active() {
                return false;
            }
            let policy = self.policy();
            let context = self.keys.context.read();
            let allowed = self
                .keys
                .rules
                .with(|rules| policy.command(key, rules, shortcut_platform(), &context))
                .is_some();
            if !allowed {
                return false;
            }
            let mut event = DispatchEvent {
                key: key.event(),
                default_prevented: false,
                propagation_stopped: false,
                inside_confirmation: false,
            };
            self.keys.dispatch(&mut event)
        })
    }
}

fn icon_button(
    icon: Icon,
    label: &str,
    disabled: impl Fn() -> bool + 'static,
    press: impl Fn() + 'static,
) -> impl IntoElement {
    button(
        ButtonContent::Icon {
            icon,
            label: label.into(),
        },
        ButtonVariant::Secondary,
        ButtonSize::IconXs,
        disabled,
        press,
    )
}

pub(crate) fn html_render<P: Platform + Clone + 'static>(
    row: HtmlRenderRow,
    client: ClientRuntime<P>,
) -> AnyElement {
    let assets = client.asset_urls();
    let loaded = signal(None::<Result<LoadedHtmlRender, ()>>);
    let environment = row.thread.environment;
    let resource = row.resource;
    watch({
        let (assets, environment, resource) =
            (assets.clone(), environment.clone(), resource.clone());
        async move {
            let result = assets
                .first_document(environment, resource)
                .await
                .map_err(|_| ());
            loaded.set(Some(result));
        }
    });

    let owner = TaskOwner::here();
    let expanding = signal(false);
    let controller = use_context::<ExpandedPage>();
    let page = row.reference;
    dynamic(move || {
        let load = loaded.get()?;
        Some(untracked(|| {
            let Ok(load) = load else {
                return unavailable(page.title.clone()).into_element();
            };
            let inline = html_document_with(
                &load.src,
                page.clone(),
                PageLinks::of(&client),
                PageControls::thread(&client, &environment),
            );
            let stretch = controller.map(|controller| {
                let (assets, environment, resource, page) = (
                    assets.clone(),
                    environment.clone(),
                    resource.clone(),
                    page.clone(),
                );
                icon_button(
                    Icon::Maximize2,
                    "Open full screen",
                    move || expanding.get(),
                    move || {
                        if expanding.get_untracked() {
                            return;
                        }
                        expanding.set(true);
                        let (assets, environment, resource, load, page) = (
                            assets.clone(),
                            environment.clone(),
                            resource.clone(),
                            load.clone(),
                            page.clone(),
                        );
                        owner.spawn(async move {
                            let src = if let Some(src) =
                                load.expansion_src(assets.now_epoch_ms() as f64)
                            {
                                Some(src.to_owned())
                            } else {
                                assets
                                    .refresh_document(&environment, resource)
                                    .await
                                    .ok()
                                    .map(|load| load.src)
                            };
                            if let Some(src) = src {
                                controller.environment.set(Some(environment.clone()));
                                controller.page.set(Some((src, page)));
                                controller.dialog.show();
                            } else {
                                toast_manager().add(ToastOptions {
                                    title: Text::content("Page unavailable"),
                                    description: Some(Text::content(
                                        "Reconnect to the environment and try again.",
                                    )),
                                    ..Default::default()
                                });
                            }
                            expanding.set(false);
                        });
                    },
                )
            });
            view()
                .app_class(tw("relative w-full"))
                .child(inline)
                .child(stretch.map(|control| {
                    view()
                        .app_class(tw("absolute right-2 top-2"))
                        .child(control)
                }))
                .into_element()
        }))
    })
    .into_element()
}

#[derive(Clone, Copy)]
struct ExpandedPage {
    dialog: DialogState,
    page: Signal<Option<(String, HtmlRenderReference)>>,
    /// The environment of the row that opened the page.
    environment: Signal<Option<EnvironmentId>>,
}

pub(crate) fn html_dialog_host<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
) -> AnyElement {
    dialog(signal(false), move |dialog| {
        let page = signal(None::<(String, HtmlRenderReference)>);
        let environment = signal(None::<EnvironmentId>);
        let close_ref = element_ref();
        provide_context(ExpandedPage {
            dialog,
            page,
            environment,
        });
        dialog.on_open_change_complete(move |open| {
            if !open {
                page.set(None);
            }
        });
        dialog_popup(
            dialog,
            PopupOptions {
                variant: Variant::Media,
                show_close_button: false,
                bottom_stick_on_mobile: false,
                initial_focus: Some(close_ref),
                ..Default::default()
            },
            move || {
                let client = client.clone();
                dynamic(move || {
                    let (src, page) = page.get()?;
                    Some(untracked(|| {
                        html_dialog(dialog, close_ref, src, page, client.clone())
                    }))
                })
            },
        )
    })
    .into_element()
}

fn html_dialog<P: Platform + Clone + 'static>(
    dialog: DialogState,
    close_ref: ElementRef,
    src: String,
    page: HtmlRenderReference,
    client: ClientRuntime<P>,
) -> impl IntoElement {
    let title = page.title.clone();
    let caption = page.title.clone();
    // TS HtmlRenderDialog: each opening starts at 100%.
    let zoom = signal(1.0_f64);
    let controls = PageControls {
        zoom: Some(zoom),
        ..PageControls::thread(&client, &page_environment())
    };
    view()
        .app_class(tw("gap-2"))
        .w(move || px((window().width.0 * 0.92).min(1176.0)))
        .child(dialog_title(dialog, move || {
            Text::content(format!("Expanded {title} preview"))
        }))
        .child(
            view()
                .app_class(tw("flex-row justify-end"))
                .child(dialog_close_with_ref(
                    dialog,
                    ButtonContent::Icon {
                        icon: Icon::X,
                        label: "Close".into(),
                    },
                    ButtonVariant::Secondary,
                    ButtonSize::IconXs,
                    || false,
                    close_ref,
                )),
        )
        .child(
            scroll()
                .app_class(tw("w-full rounded-lg bg-background p-4"))
                .max_h(move || {
                    let height = window().height.0;
                    px((height * 0.86).min(height - 160.0).max(80.0))
                })
                .child(html_document_with(
                    &src,
                    page,
                    PageLinks::of(&client),
                    controls,
                )),
        )
        .child(zoom_controls(caption, zoom))
}

/// The environment whose bindings a page in the dialog must not reach. The dialog is opened from a
/// row of the visible thread, whose environment the controller carries.
fn page_environment() -> EnvironmentId {
    use_context::<ExpandedPage>()
        .and_then(|expanded| expanded.environment.get_untracked())
        .unwrap_or_else(|| EnvironmentId(String::new()))
}

/// TS `HtmlRenderDialog`'s footer: the page's title, then zoom out, the level (which resets to
/// 100%) and zoom in, a quarter at a time between 50% and 200%.
fn zoom_controls(title: String, zoom: Signal<f64>) -> impl IntoElement {
    let reset_label = t("Reset zoom");
    view()
        .app_class(tw(
            "min-w-0 flex-row items-center justify-center gap-3 text-xs text-muted-foreground",
        ))
        .child(text(SharedString::from(title)).app_class(tw("truncate")))
        .child(
            view()
                .app_class(tw("shrink-0 flex-row items-center gap-1"))
                .child(icon_button(
                    Icon::Minus,
                    &t("Zoom out"),
                    move || zoom.get() <= HTML_RENDER_MIN_ZOOM,
                    move || zoom.update(|value| *value = step_html_render_zoom(*value, -1)),
                ))
                .child(
                    nsh_base::button()
                        .accessibility_label(Some(SharedString::from(reset_label)))
                        .on_press(move || zoom.set(1.0))
                        .app_class(tw("rounded-md px-2 py-1 tabular-nums"))
                        .child(text(move || html_render_zoom_label(zoom.get()))),
                )
                .child(icon_button(
                    Icon::Plus,
                    &t("Zoom in"),
                    move || zoom.get() >= HTML_RENDER_MAX_ZOOM,
                    move || zoom.update(|value| *value = step_html_render_zoom(*value, 1)),
                )),
        )
}

/// A page as it shows in a shared guest transcript: no app shortcuts, images or zoom.
pub(crate) fn html_document(
    src: &str,
    page: HtmlRenderReference,
    links: PageLinks,
) -> impl IntoElement + use<> {
    html_document_with(src, page, links, PageControls::default())
}

/// Port of BrowserDocumentFrame.tsx `HtmlRenderDocument`'s message handling for one page.
#[derive(Clone)]
pub(super) struct PageFrame {
    session: GuestSession,
    content: Signal<Option<f64>>,
    asking: Signal<bool>,
    owner: TaskOwner,
    links: PageLinks,
    images: Option<Signal<Option<HtmlRenderImageRequest>>>,
    shortcuts: Option<ShortcutReplay>,
}

impl PageFrame {
    fn receive(&self, event: &GuestEvent) {
        if !self.session.event(event) {
            return;
        }
        let GuestEvent::Message(message) = event else {
            return;
        };
        if message.channel != GuestChannelKind::Port || !self.session.live(message.generation) {
            return;
        }
        let Ok(data) = serde_json::from_str::<Value>(&message.data) else {
            return;
        };
        self.handle(
            message.generation,
            &data,
            message.activated,
            message.focused,
        );
    }

    /// One message of the live document `generation`.
    pub(super) fn handle(
        &self,
        generation: GuestGeneration,
        data: &Value,
        activated: Option<bool>,
        focused: bool,
    ) {
        if let Some(height) = read_html_render_content_height(data) {
            self.content.set(Some(height));
            return;
        }
        // TS: links, keys and images need the frame's focus and the reader's recent input, so a
        // page cannot act for the reader on load. Here the engine attests the guest's own
        // activation; where it cannot (the web), the frame's focus stands in, as for links.
        if !using_frame(activated, focused) {
            return;
        }
        if let Some(key) = read_html_render_key_down(data) {
            if let Some(shortcuts) = &self.shortcuts {
                shortcuts.replay(&key);
            }
            return;
        }
        if let Some(request) = read_html_render_image_request(data) {
            if let Some(images) = self.images {
                images.set(Some(request));
            }
            return;
        }
        if !self.asking.get_untracked()
            && data["jsonrpc"] == "2.0"
            && data["method"] == "ui/open-link"
            && let Some(url) = data["params"]["url"].as_str()
            && let Some(url) = (self.links.check)(url)
            && (url.starts_with("https://") || url.starts_with("http://"))
        {
            self.asking.set(true);
            let (links, session, asking) = (self.links.clone(), self.session.clone(), self.asking);
            let id = data["id"].clone();
            self.owner.spawn(async move {
                if ask(format!("Open {url}?")).await
                    && session.live(generation)
                    && (links.open)(url).await
                {
                    session.post(generation, &json!({"jsonrpc":"2.0","id":id,"result":{}}));
                }
                let _ = asking.try_set(false);
            });
        }
    }
}

/// TS HtmlRenderFrame: the timeline row is pinned while the page's image is shown over it, and
/// released when the viewer closes or goes.
fn pin_while_shown(images: Signal<Option<HtmlRenderImageRequest>>) {
    if let Some(pin) = use_context::<super::mcp::FullscreenPin>() {
        let id = super::mcp::next_frame_id();
        effect(move || pin.set(id, images.with(Option::is_some)));
        cleanup(move || pin.set(id, false));
    }
}

pub(crate) fn html_document_with(
    src: &str,
    page: HtmlRenderReference,
    links: PageLinks,
    controls: PageControls,
) -> impl IntoElement + use<> {
    let session = GuestSession::new();
    let width = signal(HTML_RENDER_COLUMN_WIDTH);
    let images = controls
        .images
        .then(|| signal(None::<HtmlRenderImageRequest>));
    let frame = PageFrame {
        session: session.clone(),
        content: signal(None),
        asking: signal(false),
        owner: TaskOwner::here(),
        links,
        images,
        shortcuts: controls.shortcuts.clone(),
    };
    if let Some(images) = images {
        pin_while_shown(images);
    }
    let content = frame.content;
    let zoom = controls.zoom;
    let initial = json!({"appearance":appearance(),"variables":theme_variables()}).to_string();
    let initial =
        percent_encoding::utf8_percent_encode(&initial, percent_encoding::NON_ALPHANUMERIC);
    let source = format!("{src}#t3-theme={initial}");
    effect({
        let session = session.clone();
        move || {
            let message = json!({"jsonrpc":"2.0","method":"ui/notifications/host-context-changed",
                "params":{"theme":appearance(),"styles":{"variables":theme_variables()}}});
            if let Some(generation) = session.document.get() {
                session.post(generation, &message);
            }
        }
    });
    // TS posts the shortcut lists once the page loaded and again whenever they change.
    if let Some(shortcuts) = controls.shortcuts {
        let session = session.clone();
        effect(move || {
            let message = shortcuts.policy().message();
            if let Some(generation) = session.document.get() {
                session.post(generation, &message);
            }
        });
    }
    if let Some(zoom) = zoom {
        let session = session.clone();
        effect(move || {
            let message = html_render_zoom_message(zoom.get());
            if let Some(generation) = session.document.get() {
                session.post(generation, &message);
            }
        });
    }
    let title = page.title.clone();
    let stopped = session.stopped;
    let document = dynamic(move || {
        if stopped.get() {
            return unavailable(title.clone()).into_element();
        }
        // Not before the platform has said how guests share credentials: a guest mounted now
        // would be taken for the page's only one, and every other guest refused.
        if !super::super::guest_ready() {
            return view().into_element();
        }
        untracked(|| {
            let page = page.clone();
            let frame = frame.clone();
            guest_view(&session, &source, &title, "fullscreen")
                .h(move || {
                    let zoom = zoom.map_or(1.0, |zoom| zoom.get());
                    px(
                        zoomed_html_render_frame_height(&page, width.get(), content.get(), zoom)
                            as f32,
                    )
                })
                .on_layout(move |bounds: &Bounds<Points>| {
                    if bounds.size.width.0 > 0.0 {
                        width.set(f64::from(bounds.size.width.0));
                    }
                })
                .on_event(move |event: &GuestEvent| frame.receive(event))
                .into_element()
        })
    });
    view()
        .app_class(tw("w-full"))
        .child(document)
        .child(images.map(page_image_dialog))
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::bindings::Scope;
    use nsh_engine::{EngineConfig, Root};
    use nsh_testing::Headless;
    use std::rc::Rc;
    use t3_client::ClientStore;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGP8z8DAwMDAxMDAwMDAAAANHQEDasKb6QAAAABJRU5ErkJggg==";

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
    fn ZoomFooter() -> impl IntoElement {
        let zoom = signal(1.0_f64);
        zoom_controls("Quarterly chart".into(), zoom)
    }

    #[test]
    fn the_dialog_zooms_a_quarter_at_a_time_between_half_and_double_and_resets() {
        let mut app = start::<ZoomFooter>();
        app.wait_for("Quarterly chart").expect("the title");
        app.wait_for("100%").expect("starts at 100%");
        for label in ["125%", "150%", "175%", "200%"] {
            app.press("role:button[Zoom in]").expect("zoom in");
            app.wait_for(label).expect(label);
        }
        // Disabled at 200%: a press changes nothing.
        let _ = app.press("role:button[Zoom in]");
        app.wait(std::time::Duration::from_millis(100))
            .expect("settle");
        assert!(app.screen().shows("200%") && !app.screen().shows("225%"));
        app.press("role:button[Reset zoom]").expect("reset");
        app.wait_for("100%").expect("back to 100%");
        for label in ["75%", "50%"] {
            app.press("role:button[Zoom out]").expect("zoom out");
            app.wait_for(label).expect(label);
        }
        let _ = app.press("role:button[Zoom out]");
        app.wait(std::time::Duration::from_millis(100))
            .expect("settle");
        assert!(app.screen().shows("50%") && !app.screen().shows("25%"));
    }

    static REPLAYED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

    fn message(method: &str, params: Value) -> Value {
        json!({"jsonrpc":"2.0","method":method,"params":params})
    }

    #[component]
    fn PageGate() -> impl IntoElement {
        let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
        provide_context(keys);
        keys.register(
            Scope::default()
                .command("commandPalette.toggle", |_| {
                    REPLAYED.lock().expect("log").push("commandPalette.toggle");
                    true
                })
                .command("chat.new", |_| {
                    REPLAYED.lock().expect("log").push("chat.new");
                    true
                }),
        );
        let images = signal(None::<HtmlRenderImageRequest>);
        let frame = PageFrame {
            session: GuestSession::new(),
            content: signal(None),
            asking: signal(false),
            owner: TaskOwner::here(),
            links: PageLinks::web(crate::runtime::services::links::link_opener_here()),
            images: Some(images),
            shortcuts: Some(ShortcutReplay::new(keys, Rc::new(Vec::new))),
        };
        let first = GuestGeneration::from_raw(1);
        // `mod`: Cmd where the engine reports Apple keys, Ctrl elsewhere.
        let modifier = if shortcut_platform() == "MacIntel" {
            "metaKey"
        } else {
            "ctrlKey"
        };
        let ctrl = |key: &str, code: &str| {
            message(
                "t3/notifications/keydown",
                json!({"key":key,"code":code,modifier:true}),
            )
        };
        let replayed = || REPLAYED.lock().expect("log").clone();
        // Heights need no reader: the page measures itself on load.
        frame.handle(
            first,
            &message("ui/notifications/size-changed", json!({"height":512})),
            Some(false),
            false,
        );
        assert_eq!(frame.content.get_untracked(), Some(512.0));
        // The engine attests the reader's own key in the page: an allowed command runs.
        frame.handle(first, &ctrl("k", "KeyK"), Some(true), true);
        assert_eq!(replayed(), ["commandPalette.toggle"]);
        // Ctrl+N starts a thread, which no page key may do.
        frame.handle(first, &ctrl("n", "KeyN"), Some(true), true);
        assert_eq!(replayed(), ["commandPalette.toggle"]);
        // The engine says the reader did not press it: nothing, even with the frame focused.
        frame.handle(first, &ctrl("k", "KeyK"), Some(false), true);
        // The web cannot attest activation: the frame's focus stands in.
        frame.handle(first, &ctrl("k", "KeyK"), None, false);
        assert_eq!(replayed(), ["commandPalette.toggle"]);
        frame.handle(first, &ctrl("k", "KeyK"), None, true);
        assert_eq!(
            replayed(),
            ["commandPalette.toggle", "commandPalette.toggle"]
        );

        let open = message(
            "t3/notifications/open-image",
            json!({"src":PNG,"name":"Chart","images":[{"src":PNG,"name":"Chart"}],"index":0}),
        );
        frame.handle(first, &open, Some(false), true);
        frame.handle(first, &open, None, false);
        assert_eq!(images.get_untracked(), None, "opened without the reader");
        frame.handle(first, &open, Some(true), true);
        assert_eq!(
            images
                .get_untracked()
                .map(|request| request.images[0].name.clone()),
            Some("Chart".into())
        );
        text(SharedString::from("Page gate finished"))
    }

    #[test]
    fn page_keys_and_images_act_only_for_the_reader_and_only_on_allowed_commands() {
        REPLAYED.lock().expect("log").clear();
        let mut app = start::<PageGate>();
        app.wait_for("text:Page gate finished")
            .expect("gate assertions passed");
    }

    static GATED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());
    static CAPTURED: std::sync::Mutex<Vec<&'static str>> = std::sync::Mutex::new(Vec::new());

    /// The review's probe: a page's key once freely, once behind a confirmation, once while a
    /// binding is being recorded, then held down.
    #[component]
    fn ReplayGate() -> impl IntoElement {
        let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
        provide_context(keys);
        keys.register(Scope::default().command("commandPalette.toggle", |event| {
            GATED.lock().expect("log").push(if event.key.repeat {
                "palette (held)"
            } else {
                "palette"
            });
            true
        }));
        let replay = ShortcutReplay::new(keys, Rc::new(Vec::new));
        let key = move |repeat: bool| {
            let mac = shortcut_platform() == "MacIntel";
            HtmlRenderKeyDown {
                key: "k".into(),
                code: "KeyK".into(),
                meta: mac,
                ctrl: !mac,
                shift: false,
                alt: false,
                repeat,
            }
        };
        let outcome = signal(String::new());
        let (free, modal) = (replay.clone(), replay);
        let free_ran = signal(false);
        set_timeout(std::time::Duration::from_millis(20), move || {
            free_ran.set(free.replay(&key(false)));
            let _ = crate::ui::confirm::request_confirm_dialog("Delete the thread?", None);
        });
        set_timeout(std::time::Duration::from_millis(160), move || {
            let behind_modal = modal.replay(&key(false));
            outcome.set(format!(
                "free {}, behind a confirmation {behind_modal}",
                free_ran.get_untracked()
            ));
        });
        view()
            .w_full()
            .h_full()
            .child(crate::ui::confirm::confirm_dialog_host())
            .child(text(move || outcome.get()))
    }

    #[test]
    fn a_page_key_runs_nothing_behind_a_confirmation() {
        GATED.lock().expect("log").clear();
        let mut sets = crate::registries();
        let mut fixtures = Registry::new();
        fixtures.register::<ReplayGate>();
        sets.push(fixtures);
        let mut app = Headless::start(EngineConfig {
            ui_sets: sets,
            viewport: size(px(640.0), px(480.0)),
            ..EngineConfig::new(Root::of::<ReplayGate>())
        })
        .expect("probe starts");
        app.wait_for("text:free true, behind a confirmation false")
            .expect("nothing behind the confirmation");
        assert_eq!(*GATED.lock().expect("log"), ["palette"]);
    }

    #[component]
    fn CaptureGate() -> impl IntoElement {
        let keys = Keybindings::attach(ClientStore::default(), signal(vec![]), signal(None));
        provide_context(keys);
        keys.register(Scope::default().command("commandPalette.toggle", |event| {
            CAPTURED.lock().expect("log").push(if event.key.repeat {
                "palette (held)"
            } else {
                "palette"
            });
            true
        }));
        let replay = ShortcutReplay::new(keys, Rc::new(Vec::new));
        let mac = shortcut_platform() == "MacIntel";
        let key = |repeat: bool| HtmlRenderKeyDown {
            key: "k".into(),
            code: "KeyK".into(),
            meta: mac,
            ctrl: !mac,
            shift: false,
            alt: false,
            repeat,
        };
        // A binding being recorded takes every key, a page's too (TS: the capture guard).
        let recording = keys.context.focus_claim("keybindingCapture");
        recording(true);
        let while_recording = replay.replay(&key(false));
        recording(false);
        // A held key replays as held, so a command that ignores repeats ignores it.
        let held = replay.replay(&key(true));
        text(SharedString::from(format!(
            "while recording {while_recording}, held {held}"
        )))
    }

    #[test]
    fn a_page_key_runs_nothing_while_a_binding_is_recorded_and_stays_a_held_key() {
        CAPTURED.lock().expect("log").clear();
        let mut app = start::<CaptureGate>();
        app.wait_for("text:while recording false, held true")
            .expect("gated");
        assert_eq!(*CAPTURED.lock().expect("log"), ["palette (held)"]);
    }

    static WEB_IMAGE: &str = "https://images.example/chart.png";

    #[component]
    fn ImageDialog() -> impl IntoElement {
        let request = signal(None::<HtmlRenderImageRequest>);
        let open = move |src: &'static str, index: usize| {
            let images = vec![
                t3_client::thread_views::html_render_controls::HtmlRenderImage {
                    src: PNG.into(),
                    name: "Chart one".into(),
                },
                t3_client::thread_views::html_render_controls::HtmlRenderImage {
                    src: src.into(),
                    name: "Chart two".into(),
                },
            ];
            request.set(Some(HtmlRenderImageRequest { images, index }));
        };
        view()
            .child(
                nsh_base::button()
                    .accessibility_label(Some(SharedString::from("Open gallery")))
                    .on_press(move || open(WEB_IMAGE, 0))
                    .child(text("Open gallery")),
            )
            .child(super::super::image::page_image_dialog(request))
    }

    /// A PNG `width` × 10, all one grey: bounded, and wide enough to pan once zoomed.
    fn wide_png(width: u32) -> String {
        let mut out = Vec::new();
        let mut encoder = png::Encoder::new(&mut out, width, 10);
        encoder.set_color(png::ColorType::Grayscale);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&vec![128; width as usize * 10]))
            .expect("png");
        t3_client::workspace::project_files::assets::preview_data_url("image/png", &out)
    }

    #[component]
    fn WideImageDialog() -> impl IntoElement {
        let request = signal(None::<HtmlRenderImageRequest>);
        let wide = wide_png(4000);
        view()
            .child(
                nsh_base::button()
                    .accessibility_label(Some(SharedString::from("Open gallery")))
                    .on_press(move || {
                        request.set(Some(HtmlRenderImageRequest {
                            images: vec![
                                t3_client::thread_views::html_render_controls::HtmlRenderImage {
                                    src: wide.clone(),
                                    name: "Wide".into(),
                                },
                                t3_client::thread_views::html_render_controls::HtmlRenderImage {
                                    src: PNG.into(),
                                    name: "Small".into(),
                                },
                                t3_client::thread_views::html_render_controls::HtmlRenderImage {
                                    src: WEB_IMAGE.into(),
                                    name: "Unavailable".into(),
                                },
                            ],
                            index: 0,
                        }))
                    })
                    .child(text("Open gallery")),
            )
            .child(super::super::image::page_image_dialog(request))
    }

    fn bounds_of(app: &Headless, id: &str) -> Bounds<Points> {
        app.screen()
            .layout_nodes()
            .into_iter()
            .find(|node| node.test_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("{id} mounted"))
            .bounds
    }

    fn start_gallery() -> Headless {
        Headless::start(EngineConfig {
            ui_sets: vec![{
                let mut registry = Registry::new();
                registry.register::<WideImageDialog>();
                registry
            }],
            viewport: size(px(1280.0), px(800.0)),
            environment: nsh_core::platform::Environment {
                os: nsh_core::platform::Os::Linux,
                idiom: nsh_core::platform::Idiom::Desktop,
                ..Default::default()
            },
            ..EngineConfig::new(Root::of::<WideImageDialog>())
        })
        .expect("probe starts")
    }

    #[test]
    fn a_gallery_image_zooms_where_clicked_pans_with_the_arrows_and_fits_again() {
        let mut app = start_gallery();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Wide (1/3)").expect("the wide image");
        app.wait_for("id:zoomable-image").expect("drawn");
        let fitted = bounds_of(&app, "zoomable-image").size.width.0;
        assert!(fitted < 1280.0, "fitted to the window: {fitted}");
        // A click zooms to 200% at the point clicked.
        app.press("id:zoomable-viewport").expect("click");

        app.wait_until("zoomed", std::time::Duration::from_secs(5), |screen| {
            screen.layout_nodes().iter().any(|node| {
                node.test_id.as_deref() == Some("zoomable-image")
                    && (node.bounds.size.width.0 - fitted * 2.0).abs() < 2.0
            })
        })
        .expect("200%");
        // The arrows pan a zoomed image instead of stepping the gallery: it moves left in its
        // viewport (the click focused it).
        let before = bounds_of(&app, "zoomable-image").origin.x.0;
        app.press_key("right").expect("pan");
        app.wait_until("panned", std::time::Duration::from_secs(5), |screen| {
            screen.layout_nodes().iter().any(|node| {
                node.test_id.as_deref() == Some("zoomable-image")
                    && node.bounds.origin.x.0 < before - 1.0
            })
        })
        .expect("panned");
        assert!(app.screen().shows("Wide (1/3)"), "the gallery stayed");
        // `0` fits again; then the arrows step the gallery.
        app.press_key("0").expect("fit");
        app.wait_until("fitted", std::time::Duration::from_secs(5), |screen| {
            screen.layout_nodes().iter().any(|node| {
                node.test_id.as_deref() == Some("zoomable-image")
                    && (node.bounds.size.width.0 - fitted).abs() < 2.0
            })
        })
        .expect("fit");
        app.press_key("right").expect("step");
        app.wait_for("Small (2/3)").expect("next image");

        app.press("role:button[Previous media]")
            .expect("back to wide");
        app.wait_for("Wide (1/3)").expect("wide again");
        app.press("id:zoomable-viewport").expect("zoom again");
        app.wait_until(
            "zoomed again",
            std::time::Duration::from_secs(5),
            |screen| {
                screen.layout_nodes().iter().any(|node| {
                    node.test_id.as_deref() == Some("zoomable-image")
                        && (node.bounds.size.width.0 - fitted * 2.0).abs() < 2.0
                })
            },
        )
        .expect("200% before leaving");
        app.press_key("shift+tab").expect("focus Previous media");
        app.press_key("enter").expect("wrap to unavailable");
        app.wait_for("Unavailable (3/3)").expect("last slide");
        app.wait_for("text:/Image unavailable/").expect("fallback");
        app.press_key("right")
            .expect("step from the unavailable slide");
        app.wait_for("Wide (1/3)")
            .expect("the former image's pan handler must not consume ArrowRight");
    }

    #[test]
    fn gallery_arrows_keep_working_when_the_focused_image_unmounts() {
        let mut app = start_gallery();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Wide (1/3)").expect("the first slide");
        app.press("id:zoomable-viewport").expect("focus and zoom");
        app.press_key("0").expect("fit the focused image");
        app.press_key("left")
            .expect("wrap to the unavailable slide");
        app.wait_for("Unavailable (3/3)").expect("the last slide");
        app.wait_for("text:/Image unavailable/").expect("fallback");
        assert_eq!(app.screen().matches("id:zoomable-viewport"), Ok(false));
        // Enter leaves the fallback unchanged when the popup has focus.
        app.press_key("enter").expect("no button is activated");
        assert!(app.screen().shows("Unavailable (3/3)"));
        app.press_key("right")
            .expect("wrap from the unavailable slide");
        app.wait_for("Wide (1/3)")
            .expect("ArrowRight still reaches the gallery");

        app.press_key("right").expect("step to the second slide");
        app.wait_for("Small (2/3)").expect("the second slide");
        app.press("id:zoomable-viewport").expect("focus and zoom");
        app.press_key("0").expect("fit the focused image");
        app.press_key("right")
            .expect("step to the unavailable slide");
        app.wait_for("Unavailable (3/3)").expect("the last slide");
        app.press_key("left")
            .expect("step back from the unavailable slide");
        app.wait_for("Small (2/3)")
            .expect("ArrowLeft still reaches the gallery");
    }

    #[test]
    fn gallery_arrows_keep_working_from_the_close_button_without_moving_focus() {
        let mut app = start_gallery();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Wide (1/3)").expect("the first slide");
        app.press_key("left").expect("step from the close button");
        app.wait_for("Unavailable (3/3)").expect("the last slide");
        app.press_key("enter")
            .expect("activate the still-focused close button");
        app.wait_for_gone("Unavailable (3/3)", std::time::Duration::from_secs(5))
            .expect("the close button kept focus");
    }

    #[test]
    fn tab_skips_the_gallery_popup_before_and_after_restoring_focus() {
        let mut app = start_gallery();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Wide (1/3)").expect("the first slide");

        app.press_key("shift+tab")
            .expect("wrap from Close to Next media");
        app.press_key("enter").expect("activate Next media");
        assert!(
            app.screen().shows("Small (2/3)"),
            "Shift+Tab must skip the unfocused popup"
        );

        app.press("id:zoomable-viewport").expect("focus and zoom");
        app.press_key("0").expect("fit");
        app.press_key("right")
            .expect("step and restore focus to the popup");
        app.wait_for("Unavailable (3/3)").expect("the last slide");
        app.press_key("left").expect("step with focus on the popup");
        app.wait_for("Small (2/3)")
            .expect("the restored popup receives gallery keys");
        app.press_key("tab").expect("move from the popup to Close");
        app.press_key("shift+tab")
            .expect("wrap from Close to Next media again");
        app.press_key("enter").expect("activate Next media");
        assert!(
            app.screen().shows("Unavailable (3/3)"),
            "Shift+Tab must skip the blurred popup"
        );
    }

    #[test]
    fn stepping_the_gallery_keeps_focus_on_the_button_the_viewport_blurred_to() {
        let mut app = start_gallery();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Wide (1/3)").expect("the first slide");
        app.press("id:zoomable-viewport").expect("focus and zoom");
        app.press_key("0").expect("fit");
        app.press_key("shift+tab").expect("focus Previous media");
        app.press_key("right").expect("step from Previous media");
        app.wait_for("Small (2/3)").expect("the second slide");
        app.press_key("enter")
            .expect("activate the still-focused Previous media button");
        app.wait_for("Wide (1/3)")
            .expect("Previous media kept focus across the slide change");
    }

    #[component]
    fn PinnedImage() -> impl IntoElement {
        let pin = super::super::mcp::FullscreenPin::provide();
        let images = signal(None::<HtmlRenderImageRequest>);
        let mounted = signal(true);
        let control = |label: &'static str, action: Box<dyn Fn()>| {
            nsh_base::button()
                .accessibility_label(Some(SharedString::from(label)))
                .on_press(action)
                .child(text(label))
        };
        view()
            .child(control(
                "Show",
                Box::new(move || {
                    images.set(Some(HtmlRenderImageRequest {
                        images: vec![
                            t3_client::thread_views::html_render_controls::HtmlRenderImage {
                                src: PNG.into(),
                                name: "Chart".into(),
                            },
                        ],
                        index: 0,
                    }));
                }),
            ))
            .child(control("Hide", Box::new(move || images.set(None))))
            .child(control("Remove page", Box::new(move || mounted.set(false))))
            .child(when(mounted, move || {
                pin_while_shown(images);
                view()
            }))
            .child(text(move || format!("pinned {}", pin.held())))
    }

    #[test]
    fn a_page_image_pins_the_timeline_only_while_it_is_shown() {
        let mut app = start::<PinnedImage>();
        app.wait_for("pinned false").expect("unpinned");
        app.press("role:button[Show]").expect("show");
        app.wait_for("pinned true").expect("pinned by the image");
        app.press("role:button[Hide]").expect("hide");
        app.wait_for("pinned false").expect("released on close");
        app.press("role:button[Show]").expect("show again");
        app.wait_for("pinned true").expect("pinned again");
        app.press("role:button[Remove page]").expect("remove");
        app.wait_for("pinned false")
            .expect("released with the page");
    }

    #[test]
    fn a_page_gallery_steps_through_its_images_and_never_fetches_a_web_address() {
        let mut app = start::<ImageDialog>();
        app.wait_for("Open gallery").expect("the page");
        app.press("role:button[Open gallery]").expect("open");
        app.wait_for("Chart one (1/2)").expect("the first image");
        app.wait_for("role:image[Chart one]")
            .expect("drawn from its bytes");
        app.press("role:button[Next media]").expect("next");
        app.wait_for("Chart two (2/2)").expect("the second image");
        // A web address the page chose is not fetched: TS's failure state.
        app.wait_for("Image unavailable. The file may have been moved or deleted.")
            .expect("refused");
        assert_eq!(app.screen().matches("role:image[Chart two]"), Ok(false));
        app.press("role:button[Next media]").expect("wraps");
        app.wait_for("Chart one (1/2)").expect("back to the first");
        app.press("role:button[Previous media]")
            .expect("previous wraps");
        app.wait_for("Chart two (2/2)").expect("the last");
        app.press("role:button[Close image preview]")
            .expect("close");
        app.wait_for_gone("Chart two (2/2)", std::time::Duration::from_secs(5))
            .expect("closed");
    }
}
