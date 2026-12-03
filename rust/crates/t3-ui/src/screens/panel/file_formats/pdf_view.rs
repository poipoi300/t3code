//! Port of PdfViewer.tsx: every page in one scrolling column (pdfLayout.ts), drawn only near the
//! viewport, with page steps, zoom and find. The helper draws each page at a fixed size, so zoom
//! scales its image; find reads each page's text from the helper. Not ported: the selectable text
//! layer and its highlights (the page is an image), and the remembered position per file.

use std::{cell::Cell, future::Future, rc::Rc, sync::Arc, time::Duration};

use nsh_core::{
    KeyCapture,
    keymap::{Key, Keystroke, Modifiers},
    prelude::*,
};
use t3_client::workspace::project_files::{
    assets::{AssetReadError, preview_data_url},
    pdf_layout::{
        MAX_FIND_TEXT, PDF_MAX_ZOOM, PDF_MIN_ZOOM, PDF_PAGE_GAP, current_pdf_page,
        pdf_find_includes, pdf_page_offsets, pdf_page_scroll_top, pdf_page_width, pdf_zoom_label,
        step_pdf_zoom, visible_pdf_pages,
    },
};

use super::{
    asset_preview,
    image::raster_info,
    isolate::{Helper, PdfSession, open_pdf},
    no_preview,
    pdf_page::PageWords,
};
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::{TaskOwner, watch},
    screens::panel::file_viewer::{PreviewAsset, file_surface_button, file_surface_loading},
    theme::tw,
    ui::{
        icon::Icon,
        input::{InputSize, text_field},
    },
};

/// TS: `readBoundedDocument`'s cap for a PDF.
const MAX_BYTES: usize = 50 * 1024 * 1024;
/// TS: the page size the viewer assumes before the first page is measured (US Letter).
const DEFAULT_PAGE_WIDTH: f64 = 612.0;
const DEFAULT_PAGE_RATIO: f64 = 792.0 / 612.0;
/// TS: the find field waits this long after the last keystroke.
const FIND_DELAY: Duration = Duration::from_millis(250);
const TOO_MUCH_TEXT: &str =
    "This PDF has too much text to search. Save it to search in another app.";

pub(crate) fn pdf_preview(asset: PreviewAsset, name: String) -> impl IntoElement {
    let helper = Helper::current();
    // Known before the file is fetched: do not download up to 50 MB only to refuse it.
    if let Some(refusal) = helper.pdf_refusal() {
        return no_preview(t(refusal)).into_element();
    }
    asset_preview(asset, MAX_BYTES, move |result| match result {
        Ok(bytes) => document(helper.clone(), name.clone(), bytes).into_element(),
        Err(AssetReadError::TooLarge) => {
            no_preview(t("Preview limited to files under 50 MB.")).into_element()
        }
        Err(AssetReadError::Unavailable) => {
            no_preview(t("The file could not be loaded. Close it and try again.")).into_element()
        }
    })
    .into_element()
}

fn document(helper: Helper, name: String, bytes: Arc<Vec<u8>>) -> impl IntoElement {
    let state = signal_with(
        None::<Result<Rc<Arc<PdfSession>>, String>>,
        SignalEquals::Never,
    );
    watch(async move {
        let session = open_pdf(helper, bytes).await;
        state.try_set(Some(session.map(|session| Rc::new(Arc::new(session)))));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let state = state.get();
            let name = name.clone();
            untracked(|| match state {
                None => file_surface_loading().into_element(),
                Some(Err(message)) => no_preview(t(&message)).into_element(),
                Some(Ok(session)) => pages((*session).clone(), name).into_element(),
            })
        }))
}

/// Where every page sits at the current width (TS: `pdfPageWidth`, `pdfPageOffsets`).
#[derive(Clone, Debug, PartialEq)]
struct Layout {
    scale: f64,
    width: f64,
    ratios: Vec<f64>,
    offsets: Vec<f64>,
}

/// A page's ratio, or the first page's while it is unmeasured (TS fills unmeasured pages with the
/// first page's shape).
fn known_ratios(measured: &[Option<f64>]) -> Vec<f64> {
    let first = measured
        .first()
        .copied()
        .flatten()
        .unwrap_or(DEFAULT_PAGE_RATIO);
    measured
        .iter()
        .map(|ratio| ratio.unwrap_or(first))
        .collect()
}

/// What a search found: the pages that match, and each page's shape, which it measured on the way.
#[derive(Debug, PartialEq)]
struct Found {
    pages: Vec<usize>,
    ratios: Vec<f64>,
}

/// TS PdfViewer's find effect: reads each page's text in order and keeps the pages that match.
/// `first` hears the first match as soon as it is found, with the shapes measured up to it, so
/// the view can go there before the scan ends. `None` once `wanted` says the search is stale.
async fn find_pages<R, F>(
    pages: usize,
    query: &str,
    mut read: R,
    wanted: impl Fn() -> bool,
    mut first: impl FnMut(usize, &[f64]),
) -> Option<Result<Found, String>>
where
    R: FnMut(usize) -> F,
    F: Future<Output = Result<PageWords, String>>,
{
    let mut found = Vec::new();
    let mut ratios = Vec::with_capacity(pages);
    let mut size = 0_usize;
    for index in 0..pages {
        let page = read(index).await;
        if !wanted() {
            return None;
        }
        let page = match page {
            Ok(page) => page,
            Err(message) => return Some(Err(message)),
        };
        ratios.push(page.size.ratio());
        // TS counts `text.length`: UTF-16 units.
        size += page.text.encode_utf16().count();
        if size > MAX_FIND_TEXT {
            return Some(Err(TOO_MUCH_TEXT.to_owned()));
        }
        if !pdf_find_includes(&page.text, query) {
            continue;
        }
        found.push(index);
        if found.len() == 1 {
            first(index, &ratios);
        }
    }
    Some(Ok(Found {
        pages: found,
        ratios,
    }))
}

/// TS: the find status beside the field.
fn find_status(finding: bool, error: Option<&str>, matches: usize, current: usize) -> String {
    if finding {
        return t("Searching…");
    }
    if let Some(error) = error {
        return t(error);
    }
    format!("{}/{matches}", if matches > 0 { current + 1 } else { 0 })
}

fn pages(session: Arc<PdfSession>, name: String) -> impl IntoElement {
    let total = session.pages;
    let owner = TaskOwner::here();
    let measured = signal(vec![None::<f64>; total]);
    let page_width = signal(DEFAULT_PAGE_WIDTH);
    let zoom = signal(None::<f64>);
    let viewport = signal((600.0_f64, 800.0_f64));
    let scroll_top = signal(0.0_f64);
    let down = element_ref();
    let across = element_ref();
    let find_field = element_ref();
    let layout = computed(move || {
        let (scale, width) = pdf_page_width(viewport.get().0, page_width.get(), zoom.get());
        let ratios = measured.with(|measured| known_ratios(measured));
        let offsets = pdf_page_offsets(&ratios, width);
        Layout {
            scale,
            width,
            ratios,
            offsets,
        }
    });
    let current = computed(move || {
        layout.with(|layout| current_pdf_page(&layout.offsets, total, scroll_top.get()))
    });
    let visible = computed(move || {
        layout.with(|layout| {
            visible_pdf_pages(
                &layout.ratios,
                &layout.offsets,
                scroll_top.get(),
                viewport.get().1,
            )
        })
    });
    let show_page = move |index: usize| {
        let top = layout.with_untracked(|layout| pdf_page_scroll_top(&layout.offsets, index));
        down.scroll_to_offset(px(top as f32), false);
    };

    // TS `changeZoom`: the page in view keeps its place across the new width.
    let anchor = Rc::new(Cell::new(None::<(usize, f64, f64)>));
    let change_zoom = {
        let anchor = anchor.clone();
        move |value: Option<f64>| {
            let page = current.get_untracked();
            let (top, width) = layout.with_untracked(|layout| (layout.offsets[page], layout.width));
            anchor.set(Some((
                page,
                scroll_top.get_untracked() - (top - PDF_PAGE_GAP),
                width,
            )));
            zoom.set(value);
        }
    };
    effect(move || {
        let (offsets, width) = layout.with(|layout| (layout.offsets.clone(), layout.width));
        if let Some((page, offset, old)) = anchor.take()
            && old != width
        {
            let top = offsets[page] - PDF_PAGE_GAP + offset * width / old;
            down.scroll_to_offset(px(top as f32), false);
        }
    });

    // Find (TS: the debounced search effect).
    let query = signal(String::new());
    let matches = signal(Vec::<usize>::new());
    let finding = signal(false);
    let find_error = signal(None::<String>);
    let match_index = signal(0_usize);
    let search = signal(0_u64);
    let find_session = session.clone();
    effect(move || {
        let text = query.get();
        let generation = search.get_untracked() + 1;
        search.set(generation);
        matches.set(Vec::new());
        find_error.set(None);
        if text.trim().is_empty() {
            finding.set(false);
            return;
        }
        let session = find_session.clone();
        set_timeout(FIND_DELAY, move || {
            if untracked(|| search.try_get()) != Some(generation) {
                return;
            }
            finding.set(true);
            find_error.set(None);
            matches.set(Vec::new());
            match_index.set(0);
            owner.spawn(async move {
                let wanted = move || untracked(|| search.try_get()) == Some(generation);
                let outcome = find_pages(
                    total,
                    &text,
                    |index| {
                        let session = session.clone();
                        async move { session.text(index).await }
                    },
                    wanted,
                    |index, ratios| {
                        measured.update(|measured| {
                            for (slot, ratio) in measured.iter_mut().zip(ratios) {
                                *slot = Some(*ratio);
                            }
                        });
                        matches.set(vec![index]);
                    },
                )
                .await;
                let Some(outcome) = outcome else { return };
                match outcome {
                    Ok(found) => {
                        measured.set(found.ratios.into_iter().map(Some).collect());
                        matches.set(found.pages);
                    }
                    Err(message) => find_error.set(Some(message)),
                }
                finding.set(false);
            });
        });
    });
    // TS: the first match is shown as soon as it is found.
    let first_match = computed(move || matches.with(|matches| matches.first().copied()));
    effect(move || {
        if let Some(page) = first_match.get() {
            untracked(|| show_page(page));
        }
    });
    let status = computed(move || {
        find_status(
            finding.get(),
            find_error.with(|error| error.clone()).as_deref(),
            matches.with(Vec::len),
            match_index.get(),
        )
    });
    // NSH's builder has no live region (TS: `role="status"`), so the status is announced.
    effect(move || {
        if query.with(|query| !query.is_empty()) {
            announce_for_accessibility(status.get());
        }
    });

    let zoom_out = change_zoom.clone();
    let zoom_in = change_zoom.clone();
    let fit = change_zoom;
    let toolbar = view()
        .app_class(tw(
            "flex min-h-10 shrink-0 flex-wrap items-center gap-1 border-b border-border/60 px-2 py-1 text-xs",
        ))
        .child(
            text(move || {
                tr(
                    "{page} / {pages} pages",
                    &[
                        ("page", Value::Int(current.get() as i64 + 1)),
                        ("pages", Value::Int(total as i64)),
                    ],
                )
            })
            .app_class(tw("mr-auto px-1 tabular-nums")),
        )
        .child(file_surface_button(
            t("Previous page"),
            Icon::ChevronUp,
            move || current.get() == 0,
            move || show_page(current.get_untracked().saturating_sub(1)),
        ))
        .child(file_surface_button(
            t("Next page"),
            Icon::ChevronDown,
            move || current.get() + 1 >= total,
            move || show_page(current.get_untracked() + 1),
        ))
        .child(file_surface_button(
            t("Zoom out"),
            Icon::Minus,
            move || layout.with(|layout| layout.scale <= PDF_MIN_ZOOM),
            move || zoom_out(Some(step_pdf_zoom(layout.with_untracked(|l| l.scale), -1))),
        ))
        .child(
            text(move || {
                let label = pdf_zoom_label(zoom.get(), layout.with(|layout| layout.scale));
                if zoom.with(Option::is_none) { t(&label) } else { label }
            })
            .app_class(tw("min-w-14 text-center tabular-nums")),
        )
        .child(file_surface_button(
            t("Zoom in"),
            Icon::Plus,
            move || layout.with(|layout| layout.scale >= PDF_MAX_ZOOM),
            move || zoom_in(Some(step_pdf_zoom(layout.with_untracked(|l| l.scale), 1))),
        ))
        .child(file_surface_button(
            t("Fit width"),
            Icon::Scan,
            || false,
            move || {
                fit(None);
                across.scroll_to_offset(px(0.0), false);
            },
        ))
        .child(
            view().app_class(tw("w-28")).child(
                text_field(
                    query,
                    t("Find in PDF"),
                    t("Find in PDF"),
                    InputSize::Default,
                    || {},
                )
                .element_ref(&find_field),
            ),
        )
        .child(when(
            move || query.with(|query| !query.is_empty()),
            move || {
                view()
                    .app_class(tw("flex items-center gap-1"))
                    .child(text(move || status.get()))
                    .child(file_surface_button(
                        t("Next matching page"),
                        Icon::ChevronDown,
                        move || matches.with(Vec::is_empty),
                        move || {
                            let count = matches.with_untracked(Vec::len);
                            if count == 0 {
                                return;
                            }
                            let next = (match_index.get_untracked() + 1) % count;
                            match_index.set(next);
                            show_page(matches.with_untracked(|matches| matches[next]));
                        },
                    ))
            },
        ));

    let find_keys = KeyCapture::keys(
        [
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            Modifiers {
                cmd: true,
                ..Modifiers::default()
            },
        ]
        .map(|modifiers| Keystroke {
            key: Key::Char('f'),
            modifiers,
        }),
    );
    let content_width = move || {
        px(layout.with(|layout| (layout.width + 2.0 * PDF_PAGE_GAP).max(viewport.get().0)) as f32)
    };
    // TS: `max(last offset, 100% + second-to-last offset - gap)`, so the last page can reach the top.
    let content_height = move || {
        let height = layout.with(|layout| {
            let offsets = &layout.offsets;
            let end = offsets.last().copied().unwrap_or(0.0);
            let before = offsets
                .len()
                .checked_sub(2)
                .map_or(PDF_PAGE_GAP, |at| offsets[at]);
            end.max(viewport.get().1 + before - PDF_PAGE_GAP)
        });
        px(height as f32)
    };
    let label = SharedString::from(name);
    view()
        .app_class(tw("flex min-h-0 min-w-0 flex-1 flex-col overflow-hidden"))
        .child(toolbar)
        .child(
            // NSH scrolls along one axis per native view (as the image viewer does).
            scroll()
                .horizontal()
                .element_ref(&across)
                .app_class(tw("min-h-0 min-w-0 w-full flex-1 bg-muted/40"))
                .on_layout(move |bounds: &Bounds<Points>| {
                    viewport.set((
                        f64::from(bounds.size.width.0),
                        f64::from(bounds.size.height.0),
                    ))
                })
                .child(
                    scroll()
                        .element_ref(&down)
                        .test_id("pdf-pages")
                        .label(label)
                        .focusable(true)
                        .w(content_width)
                        .h(move || px(viewport.get().1 as f32))
                        .on_scroll(move |event: &ScrollEvent| {
                            scroll_top.set(f64::from(event.offset.y.0))
                        })
                        .capture_keys(find_keys)
                        .on_key_down(move |event: &KeyEvent| {
                            let modifiers = event.modifiers;
                            if (modifiers.ctrl || modifiers.cmd) && event.key == "f" {
                                find_field.focus();
                            }
                        })
                        .child(
                            view()
                                .app_class(tw("relative"))
                                .w(content_width)
                                .h(content_height)
                                .child(each(
                                    move || visible.get(),
                                    |index| *index,
                                    move |index, _| {
                                        drawn_page(
                                            session.clone(),
                                            index.get_untracked(),
                                            layout,
                                            viewport,
                                            measured,
                                            page_width,
                                        )
                                    },
                                )),
                        ),
                ),
        )
}

/// One page, at its place in the column (TS `PdfPage` in its positioned box). Its image is asked
/// for when the page comes near the viewport and dropped when it leaves.
fn drawn_page(
    session: Arc<PdfSession>,
    index: usize,
    layout: Memo<Layout>,
    viewport: Signal<(f64, f64)>,
    measured: Signal<Vec<Option<f64>>>,
    page_width: Signal<f64>,
) -> impl IntoElement {
    let label = tr("Page {page}", &[("page", Value::Int(index as i64 + 1))]);
    let data = signal_with(None::<Result<Rc<String>, String>>, SignalEquals::Never);
    watch(async move {
        let drawn = match session.page(index).await {
            // The bytes came from the process that parsed the file: they are checked like any
            // other image before the platform decodes them.
            Ok(image) => match raster_info(&image.png) {
                Some((mime, _, _)) => {
                    let ratio = image.size.ratio();
                    if let Some(mut ratios) = untracked(|| measured.try_get())
                        && let Some(slot) = ratios.get_mut(index)
                        && *slot != Some(ratio)
                    {
                        *slot = Some(ratio);
                        measured.try_set(ratios);
                    }
                    if index == 0 {
                        page_width.try_set(f64::from(image.size.width));
                    }
                    Ok(Rc::new(preview_data_url(mime, &image.png)))
                }
                None => Err("This PDF page could not render.".to_owned()),
            },
            Err(message) => Err(message),
        };
        data.try_set(Some(drawn));
    });
    let width = move || layout.with(|layout| layout.width);
    let height = move || layout.with(|layout| layout.width * layout.ratios[index]);
    view()
        .app_class(tw("absolute overflow-hidden bg-white shadow-sm"))
        .top(move || px(layout.with(|layout| layout.offsets[index]) as f32))
        .left(move || px((PDF_PAGE_GAP.max((viewport.get().0 - width()) / 2.0)) as f32))
        .w(move || px(width() as f32))
        .h(move || px(height() as f32))
        .child(dynamic(move || {
            let data = data.get();
            let label = label.clone();
            untracked(|| match data {
                None => None,
                Some(Err(message)) => Some(
                    view()
                        .role(AccessibilityRole::Alert)
                        .app_class(tw(
                            "size-full items-center justify-center p-4 text-center text-sm text-neutral-700",
                        ))
                        .child(text(t(&message)))
                        .into_element(),
                ),
                Some(Ok(source)) => Some(
                    image(nsh_core::element::ImageSrc::from((*source).clone()))
                        .role(AccessibilityRole::Image)
                        .label(SharedString::from(label))
                        .w(move || px(width() as f32))
                        .h(move || px(height() as f32))
                        .into_element(),
                ),
            })
        }))
}

#[cfg(test)]
#[path = "pdf_view_tests.rs"]
mod tests;
