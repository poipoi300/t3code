use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use serde_json::{Value, json};
use t3_client::{
    composition::ClientRuntime,
    mcp_apps::{GuestGeneration, GuestIngress},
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
use super::{appearance, ask, guest_message, guest_view, send, theme_variables, unavailable};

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
            let inline = html_document(&load.src, page.clone(), signal(1.0), client.clone());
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
    let zoom = signal(1.0_f64);
    let reset = move || zoom.set(1.0);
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
                .child(html_document(&src, page, zoom, client)),
        )
        .child(
            view()
                .app_class(tw("flex-row items-center justify-center gap-2"))
                .child(icon_button(
                    Icon::Minus,
                    "Zoom out",
                    move || zoom.get() <= 0.5,
                    move || zoom.update(|value| *value = (*value - 0.25).max(0.5)),
                ))
                .child(button(
                    ButtonContent::Custom {
                        label: crate::i18n::t("Reset zoom"),
                        child: text(move || {
                            SharedString::from(format!("{:.0}%", zoom.get() * 100.0))
                        })
                        .into_element(),
                    },
                    ButtonVariant::Secondary,
                    ButtonSize::Xs,
                    || false,
                    reset,
                ))
                .child(icon_button(
                    Icon::Plus,
                    "Zoom in",
                    move || zoom.get() >= 2.0,
                    move || zoom.update(|value| *value = (*value + 0.25).min(2.0)),
                )),
        )
}

fn html_document<P: Platform + Clone + 'static>(
    src: &str,
    page: HtmlRenderReference,
    zoom: Signal<f64>,
    client: ClientRuntime<P>,
) -> impl IntoElement + use<P> {
    let handle = element_ref();
    let width = signal(HTML_RENDER_COLUMN_WIDTH);
    let content = signal(None);
    let stopped = signal(false);
    let loaded = signal(false);
    let asking = signal(false);
    let generation = GuestGeneration::default();
    cleanup({
        let generation = generation.clone();
        move || generation.close()
    });
    let ingress = Rc::new(RefCell::new(GuestIngress::new(generation.clone())));
    let owner = TaskOwner::here();
    let assets = client.asset_urls();
    let source = src.split('#').next().unwrap_or(src);
    let initial = json!({"appearance":appearance(),"variables":theme_variables()}).to_string();
    let initial =
        percent_encoding::utf8_percent_encode(&initial, percent_encoding::NON_ALPHANUMERIC);
    let source = format!("{source}#t3-theme={initial}");
    let theme = || {
        json!({"jsonrpc":"2.0","method":"ui/notifications/host-context-changed",
        "params":{"theme":appearance(),"styles":{"variables":theme_variables()}}})
    };
    effect(move || {
        let zoom = zoom.get();
        let theme = theme();
        if loaded.get() {
            handle.post_message(format!("Z{zoom}"));
            send(handle, &theme);
        }
    });
    let title = page.title.clone();
    let child = guest_view(handle, &source, &title, "fullscreen", false)
        .h(move || {
            if stopped.get() {
                return px(0.0);
            }
            let zoom = zoom.get();
            px((html_render_frame_height(&page, width.get() / zoom, content.get()) * zoom) as f32)
        })
        .on_layout(move |bounds: &Bounds<Points>| {
            if bounds.size.width.0 > 0.0 {
                width.set(f64::from(bounds.size.width.0));
            }
        })
        .on_error({
            let generation = generation.clone();
            move |_: &str| {
                generation.close();
                stopped.set(true);
            }
        })
        .on_load(move |_: &WebNavigation| {
            handle.post_message("T");
            loaded.set(true);
        })
        .on_message(move |data: &str| {
            if data == "X" {
                generation.close();
                stopped.set(true);
                return;
            }
            let Some((active, data)) = guest_message(data) else {
                return;
            };
            if !ingress
                .borrow_mut()
                .accept(&generation, assets.monotonic_ms(), data)
            {
                return;
            }
            let Ok(message) = serde_json::from_str::<Value>(data) else {
                return;
            };
            if let Some(height) = read_html_render_content_height(&message) {
                content.set(Some(height));
            } else if active
                && !asking.get_untracked()
                && message["jsonrpc"] == "2.0"
                && message["method"] == "ui/open-link"
                && let Some(url) = message["params"]["url"].as_str()
                && let Some(url) = client.external_link(url)
                && (url.starts_with("https://") || url.starts_with("http://"))
            {
                asking.set(true);
                let (client, generation) = (client.clone(), generation.clone());
                let id = message["id"].clone();
                owner.spawn(async move {
                    if ask(format!("Open {url}?")).await
                        && generation.is_live()
                        && client.open_external_url(url).await.is_ok()
                        && generation.is_live()
                    {
                        send(handle, &json!({"jsonrpc":"2.0","id":id,"result":{}}));
                    }
                    asking.set(false);
                });
            }
        });
    view().app_class(tw("w-full")).child(child).child(when(
        move || stopped.get(),
        move || unavailable(title.clone()),
    ))
}
