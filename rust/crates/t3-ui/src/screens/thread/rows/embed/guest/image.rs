//! Port of apps/web/src/components/chat/ExpandedImageDialog.tsx as `HtmlRenderDocument` opens it
//! for a page's `t3/notifications/open-image` (BrowserDocumentFrame.tsx).
//!
//! The page chose every address it sends. TS hands each to an `<img>` in the app's own page; here
//! the app draws the image itself, so it draws only an inline image's own bytes, and only a
//! bounded still raster (the file viewer's check). It never fetches an address a page chose: a
//! web image shows the dialog's failure state, as an image TS could not load does. The image zooms
//! and pans (`ZoomableImage`: `crate::screens::preview::zoom`). The media actions are not ported
//! here.

use nsh_core::prelude::*;
use t3_client::{
    thread_views::html_render_controls::{HtmlRenderImageRequest, inline_image_bytes},
    workspace::project_files::assets::preview_data_url,
};

use crate::{
    i18n::{Text, t},
    screens::{panel::file_formats::raster_info, preview::zoom::ZoomHandle},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            DialogState, PopupOptions, Variant, dialog, dialog_close_with_ref,
            dialog_popup_with_surface, dialog_title,
        },
        icon::Icon,
    },
};

/// An image the app can draw: a data URL it made from bytes it checked, and the image's size.
pub(super) fn drawable_image(src: &str) -> Option<(String, (u32, u32))> {
    let bytes = inline_image_bytes(src)?;
    let (mime, width, height) = raster_info(&bytes)?;
    Some((preview_data_url(mime, &bytes), (width, height)))
}

/// The position `offset` steps from `index` in a gallery of `count`, wrapping (TS: arrow keys and
/// the buttons step through the page's images in a loop).
pub(super) fn gallery_position(index: usize, offset: i64, count: usize) -> usize {
    if count == 0 {
        return 0;
    }
    let count = count as i64;
    ((index as i64 + offset) % count + count) as usize % count as usize
}

/// The dialog that shows the image a page asked for; it opens when `request` is set and clears it
/// once closed.
pub(super) fn page_image_dialog(request: Signal<Option<HtmlRenderImageRequest>>) -> AnyElement {
    dialog(signal(false), move |dialog| {
        let offset = signal(0_i64);
        let close_ref = element_ref();
        let popup_ref = element_ref();
        effect(move || {
            if request.with(Option::is_some) {
                offset.set(0);
                dialog.show();
            }
        });
        dialog.on_open_change_complete(move |open| {
            if !open {
                request.set(None);
            }
        });
        dialog_popup_with_surface(
            dialog,
            PopupOptions {
                variant: Variant::Media,
                show_close_button: false,
                bottom_stick_on_mobile: false,
                initial_focus: Some(close_ref),
                popup_ref: Some(popup_ref),
                ..Default::default()
            },
            move |popup| {
                let popup_focusable = signal(false);
                let restore_popup_focus = move || {
                    // NSH requires a Tab stop for programmatic view focus.
                    popup_focusable.set(true);
                    popup_ref.focus();
                };
                let zoom = ZoomHandle::default();
                let pan = zoom.clone();
                popup
                    .focusable(popup_focusable)
                    .on_blur(move || popup_focusable.set(false))
                    .on_key_down(move |event: &nsh_core::KeyEvent| {
                        let Some(count) = request.with_untracked(|request| {
                            request.as_ref().map(|request| request.images.len())
                        }) else {
                            return;
                        };
                        // TS: a zoomed image pans with the arrows before the gallery steps.
                        if pan.pan(event.key.as_ref()) || count <= 1 {
                            return;
                        }
                        let by = match event.key.as_ref() {
                            "ArrowLeft" => -1,
                            "ArrowRight" => 1,
                            _ => return,
                        };
                        offset.update(|offset| *offset += by);
                    })
                    .child(dynamic(move || {
                        let request = request.get()?;
                        Some(untracked(|| {
                            gallery(
                                dialog,
                                close_ref,
                                restore_popup_focus,
                                request,
                                offset,
                                zoom.clone(),
                            )
                        }))
                    }))
            },
        )
    })
    .into_element()
}

fn gallery(
    dialog: DialogState,
    close_ref: ElementRef,
    restore_popup_focus: impl Fn() + 'static,
    request: HtmlRenderImageRequest,
    offset: Signal<i64>,
    zoom: ZoomHandle,
) -> impl IntoElement {
    let count = request.images.len();
    let images = std::rc::Rc::new(request.images);
    let start = request.index;
    let position = computed(move || gallery_position(start, offset.get(), count));
    let step = move |by: i64| offset.update(|offset| *offset += by);
    let navigation = |icon: Icon, label: &'static str, by: i64| {
        (count > 1).then(|| {
            button(
                ButtonContent::Icon {
                    icon,
                    label: t(label),
                },
                ButtonVariant::Secondary,
                ButtonSize::IconSm,
                || false,
                move || step(by),
            )
        })
    };
    let shown = images.clone();
    let captioned = images.clone();
    view()
        .app_class(tw("relative items-center gap-2"))
        .child(dialog_title(dialog, || {
            Text::content("Expanded image preview".to_owned())
        }))
        .child(
            view()
                .app_class(tw("w-full flex-row justify-end"))
                .child(dialog_close_with_ref(
                    dialog,
                    ButtonContent::Icon {
                        icon: Icon::X,
                        label: t("Close image preview"),
                    },
                    ButtonVariant::Secondary,
                    ButtonSize::IconSm,
                    || false,
                    close_ref,
                )),
        )
        .child(
            view()
                .app_class(tw("flex-row items-center gap-2"))
                .child(navigation(Icon::ChevronLeft, "Previous media", -1))
                .child(dynamic(move || {
                    let image = shown[position.get()].clone();
                    // Base UI's restoreFocus: "popup" when the focused viewport disappears.
                    if zoom.clear() {
                        restore_popup_focus();
                    }
                    let zoom = zoom.clone();
                    Some(untracked(|| picture(&image.src, &image.name, zoom)))
                }))
                .child(navigation(Icon::ChevronRight, "Next media", 1)),
        )
        .child(
            text(move || {
                let image = &captioned[position.get()];
                if count > 1 {
                    format!("{} ({}/{count})", image.name, position.get() + 1)
                } else {
                    image.name.clone()
                }
            })
            .app_class(tw("truncate text-xs text-white/80")),
        )
}

fn picture(src: &str, name: &str, zoom: ZoomHandle) -> AnyElement {
    let Some((data, (width, height))) = drawable_image(src) else {
        // TS: `w-[min(var(--media-width),32rem)]`, `h-48`.
        return view()
            .role(AccessibilityRole::Alert)
            .w(|| px((window().width.0 * 0.6).min(512.0)))
            .h(px(192.0))
            .app_class(tw(
                "items-center justify-center rounded-lg border border-border/70 bg-black p-6 text-center text-sm text-white",
            ))
            .child(text(t(
                "Image unavailable. The file may have been moved or deleted.",
            )))
            .into_element();
    };
    crate::screens::preview::zoom::zoomable_image(
        data,
        name.to_owned(),
        Some((width, height)),
        false,
        zoom,
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAFklEQVR4nGP8z8DAwMDAxMDAwMDAAAANHQEDasKb6QAAAABJRU5ErkJggg==";

    fn data(mime: &str, bytes: &[u8]) -> String {
        preview_data_url(mime, bytes)
    }

    #[test]
    fn only_a_bounded_inline_raster_is_drawn() {
        let (url, size) = drawable_image(PNG).expect("a small inline PNG");
        assert!(url.starts_with("data:image/png;base64,"));
        assert_eq!(size, (2, 2));
        // Bytes that call themselves an image but are a script-bearing SVG, or not an image.
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"><script>alert(2)</script></svg>"#;
        assert_eq!(drawable_image(&data("image/svg+xml", svg)), None);
        assert_eq!(drawable_image(&data("image/png", svg)), None);
        assert_eq!(drawable_image(&data("image/png", b"not an image")), None);
        // A PNG header that claims a frame far past the bound.
        let mut bomb = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bomb.extend(65535_u32.to_be_bytes());
        bomb.extend(65535_u32.to_be_bytes());
        bomb.extend([8, 2, 0, 0, 0]);
        assert_eq!(drawable_image(&data("image/png", &bomb)), None);
        // Never an address: nothing is fetched.
        for src in [
            "http://images.example/a.png",
            "https://images.example/a.png",
        ] {
            assert_eq!(drawable_image(src), None);
        }
    }
}
