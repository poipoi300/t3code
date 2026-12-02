use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    platform::Platform,
    thread_views::embedded_content::{
        HTML_RENDER_COLUMN_WIDTH, HtmlRenderReference, LoadedHtmlRender, html_render_frame_height,
        read_html_render_content_height,
    },
};

use crate::{
    i18n::Text,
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
    GuestChannelKind, GuestEvent, GuestSession, appearance, ask, guest_view, theme_variables,
    unavailable, using_frame,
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
            let inline = html_document(&load.src, page.clone(), PageLinks::of(&client));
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
}

pub(crate) fn html_dialog_host<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
) -> AnyElement {
    dialog(signal(false), move |dialog| {
        let page = signal(None::<(String, HtmlRenderReference)>);
        let close_ref = element_ref();
        provide_context(ExpandedPage { dialog, page });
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
                .child(html_document(&src, page, PageLinks::of(&client))),
        )
}

pub(crate) fn html_document(
    src: &str,
    page: HtmlRenderReference,
    links: PageLinks,
) -> impl IntoElement + use<> {
    let session = GuestSession::new();
    let width = signal(HTML_RENDER_COLUMN_WIDTH);
    let content = signal(None);
    let asking = signal(false);
    let owner = TaskOwner::here();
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
    let title = page.title.clone();
    let stopped = session.stopped;
    dynamic(move || {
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
            let session = session.clone();
            let links = links.clone();
            guest_view(&session, &source, &title, "fullscreen")
                .h(move || px(html_render_frame_height(&page, width.get(), content.get()) as f32))
                .on_layout(move |bounds: &Bounds<Points>| {
                    if bounds.size.width.0 > 0.0 {
                        width.set(f64::from(bounds.size.width.0));
                    }
                })
                .on_event(move |event: &GuestEvent| {
                    if !session.event(event) {
                        return;
                    }
                    let GuestEvent::Message(message) = event else {
                        return;
                    };
                    if message.channel != GuestChannelKind::Port
                        || !session.live(message.generation)
                    {
                        return;
                    }
                    let Ok(data) = serde_json::from_str::<Value>(&message.data) else {
                        return;
                    };
                    if let Some(height) = read_html_render_content_height(&data) {
                        content.set(Some(height));
                    } else if using_frame(message.activated, message.focused)
                        && !asking.get_untracked()
                        && data["jsonrpc"] == "2.0"
                        && data["method"] == "ui/open-link"
                        && let Some(url) = data["params"]["url"].as_str()
                        && let Some(url) = (links.check)(url)
                        && (url.starts_with("https://") || url.starts_with("http://"))
                    {
                        asking.set(true);
                        let (links, session) = (links.clone(), session.clone());
                        let generation = message.generation;
                        let id = data["id"].clone();
                        owner.spawn(async move {
                            if ask(format!("Open {url}?")).await
                                && session.live(generation)
                                && (links.open)(url).await
                            {
                                session.post(
                                    generation,
                                    &json!({"jsonrpc":"2.0","id":id,"result":{}}),
                                );
                            }
                            let _ = asking.try_set(false);
                        });
                    }
                })
                .into_element()
        })
    })
}
