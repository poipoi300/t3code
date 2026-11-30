//! Port of PdfViewer.tsx's paging: one drawn page at a time, with the image viewer's zoom. The
//! web scrolls through pages and searches their text layer; neither is here.

use std::{rc::Rc, sync::Arc};

use nsh_core::prelude::*;
use t3_client::workspace::project_files::assets::{AssetReadError, preview_data_url};

use super::{
    asset_preview,
    image::{preview_image_content, raster_info},
    isolate::{Helper, PdfSession, open_pdf},
    no_preview,
};
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::watch,
    screens::panel::file_viewer::{PreviewAsset, file_surface_button, file_surface_loading},
    theme::tw,
    ui::icon::Icon,
};

/// TS: `readBoundedDocument`'s cap for a PDF.
const MAX_BYTES: usize = 50 * 1024 * 1024;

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

fn pages(session: Arc<PdfSession>, name: String) -> impl IntoElement {
    let total = session.pages;
    let page = signal(0_usize);
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(
            view()
                .app_class(tw("flex min-h-10 shrink-0 items-center gap-1 border-b border-border/60 px-3 text-xs tabular-nums"))
                .child(text(move || {
                    tr(
                        "{page} / {pages} pages",
                        &[
                            ("page", Value::Int(page.get() as i64 + 1)),
                            ("pages", Value::Int(total as i64)),
                        ],
                    )
                })
                .app_class(tw("mr-auto")))
                .child(file_surface_button(
                    t("Previous page"),
                    Icon::ChevronLeft,
                    move || page.get() == 0,
                    move || page.update(|page| *page = page.saturating_sub(1)),
                ))
                .child(file_surface_button(
                    t("Next page"),
                    Icon::ChevronRight,
                    move || page.get() + 1 >= total,
                    move || page.update(|page| *page += 1),
                )),
        )
        .child(dynamic(move || {
            let number = page.get();
            untracked(|| rendered_page(session.clone(), &name, number).into_element())
        }))
}

fn rendered_page(session: Arc<PdfSession>, name: &str, page: usize) -> impl IntoElement {
    let label = tr(
        "{name}, page {page}",
        &[
            ("name", Value::Text(name.to_owned())),
            ("page", Value::Int(page as i64 + 1)),
        ],
    );
    let data = signal_with(None::<Result<Rc<Vec<u8>>, String>>, SignalEquals::Never);
    watch(async move {
        data.try_set(Some(session.page(page).await.map(Rc::new)));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let data = data.get();
            let label = label.clone();
            untracked(|| match data {
                None => file_surface_loading().into_element(),
                Some(Err(message)) => no_preview(t(&message)).into_element(),
                // The bytes came from the process that parsed the file: they are checked like
                // any other image before the platform decodes them.
                Some(Ok(png)) => match raster_info(&png) {
                    Some((mime, width, height)) => {
                        preview_image_content(preview_data_url(mime, &png), &label, (width, height))
                            .into_element()
                    }
                    None => no_preview(t("This PDF page could not render.")).into_element(),
                },
            })
        }))
}
