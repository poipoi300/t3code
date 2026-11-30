//! Port of OfficeViewer.tsx and OpenXmlOfficeViewer.tsx for docx, xlsx and pptx.
//!
//! The web lays these out with its own engines; this client has none, so it shows what they
//! hold: Word text, lists and tables in bounded parts, a workbook's cell values by sheet, row
//! page and column page, and a presentation one slide's outline at a time.

use std::{rc::Rc, sync::Arc};

use nsh_core::prelude::*;
use t3_client::workspace::project_files::assets::AssetReadError;

use super::{
    asset_preview, column_label, count_label, file_surface_notice, grid,
    isolate::{Helper, OfficeSession, open_office},
    no_preview,
    office::{self, Block, COLUMN_PAGE, OfficeKind, Part, ROW_PAGE, Section},
};
use crate::{
    i18n::{Value, t, tr},
    runtime::tasks::watch,
    screens::panel::file_viewer::{
        PreviewAsset, file_surface_button, file_surface_loading, file_surface_toggle,
    },
    theme::{cn, tw},
    ui::icon::Icon,
};

const CELL_WIDTH: f32 = 160.0;
/// A list item's mark.
const BULLET: &str = "\u{2022}";

/// OfficeViewer.tsx's failure: the reason, and what to do instead.
fn failure(message: &str) -> impl IntoElement {
    no_preview(tr(
        "{error} Save it or open it in another app.",
        &[("error", Value::Text(t(message)))],
    ))
}

pub(crate) fn office_preview(asset: PreviewAsset, kind: OfficeKind) -> impl IntoElement {
    let helper = Helper::current();
    asset_preview(asset, office::MAX_BYTES, move |result| match result {
        Ok(bytes) => document(helper.clone(), kind, bytes).into_element(),
        Err(AssetReadError::TooLarge) => {
            failure("Preview limited to files under 50 MB.").into_element()
        }
        Err(AssetReadError::Unavailable) => {
            failure("The file could not be loaded. Close it and try again.").into_element()
        }
    })
}

fn document(helper: Helper, kind: OfficeKind, bytes: Arc<Vec<u8>>) -> impl IntoElement {
    let state = signal_with(
        None::<Result<Rc<Arc<OfficeSession>>, String>>,
        SignalEquals::Never,
    );
    watch(async move {
        let session = open_office(helper, kind, bytes).await;
        state.try_set(Some(session.map(|session| Rc::new(Arc::new(session)))));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let state = state.get();
            untracked(|| match state {
                None => file_surface_loading().into_element(),
                Some(Err(message)) => failure(&message).into_element(),
                Some(Ok(session)) => opened((*session).clone()).into_element(),
            })
        }))
}

/// Which section and which of its pages show.
#[derive(Clone, Copy)]
struct Position {
    section: Signal<usize>,
    page: Signal<u32>,
    column: Signal<u32>,
}

impl Position {
    fn open(self, section: usize) {
        batch(|| {
            self.section.set(section);
            self.page.set(0);
            self.column.set(0);
        });
    }
}

fn opened(session: Arc<OfficeSession>) -> impl IntoElement {
    let kind = session.outline.kind;
    let truncated = session.outline.truncated;
    let sections = Rc::new(session.outline.sections.clone());
    let at = Position {
        section: signal(0),
        page: signal(0),
        column: signal(0),
    };
    let notice = match kind {
        OfficeKind::Workbook => "Cell values only. Charts, images, and formatting are not shown.",
        OfficeKind::Word | OfficeKind::Presentation => {
            "Text and tables only. Layout, images and embedded objects are not shown."
        }
    };
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child((kind == OfficeKind::Workbook).then(|| sheet_tabs(sections.clone(), at)))
        .child((kind == OfficeKind::Presentation).then(|| slide_pager(sections.len(), at)))
        .child(page_pager(kind, sections.clone(), at))
        .child(file_surface_notice(t(notice)))
        .child(truncated.then(|| {
            file_surface_notice(t(
                "Preview limited. Save it or open it in another app to read the full document.",
            ))
        }))
        .child(dynamic(move || {
            let (section, page, column) = (at.section.get(), at.page.get(), at.column.get());
            untracked(|| section_part(session.clone(), section, page, column).into_element())
        }))
}

const TOOLBAR: &str = "flex min-h-10 shrink-0 items-center gap-2 border-b border-border/60 px-3 text-xs text-muted-foreground tabular-nums";

fn sheet_tabs(sections: Rc<Vec<Section>>, at: Position) -> impl IntoElement {
    let status = sections.clone();
    view()
        .app_class(tw("flex shrink-0 flex-col"))
        .child(
            scroll().horizontal().child(
                view()
                    .app_class(tw(
                        "flex shrink-0 items-center gap-1 border-b border-border/60 px-3",
                    ))
                    .children(sections.iter().enumerate().map(|(index, sheet)| {
                        let name = sheet.title.clone();
                        file_surface_toggle(
                            computed(move || at.section.get() == index),
                            move |_| name.clone(),
                            |_| Icon::Table2,
                            move || at.open(index),
                        )
                    })),
            ),
        )
        .child(text(move || {
            let index = at.section.get();
            let sheet = &status[index];
            format!(
                "{} · {} · {}",
                tr(
                    "Sheet {page} of {pages}",
                    &[
                        ("page", Value::Int(index as i64 + 1)),
                        ("pages", Value::Int(status.len() as i64)),
                    ],
                ),
                count_label(sheet.rows as usize, "{count} row", "{count} rows"),
                count_label(sheet.columns as usize, "{count} column", "{count} columns"),
            )
        })
        .app_class(tw("shrink-0 border-b border-border/60 px-3 py-2 text-xs text-muted-foreground tabular-nums")))
}

/// A previous button, a position and a next button.
fn pager(
    previous: String,
    next: String,
    label: impl Fn() -> String + 'static,
    position: Signal<u32>,
    count: impl Fn() -> u32 + Copy + 'static,
    go: impl Fn(u32) + Copy + 'static,
) -> impl IntoElement {
    view()
        .app_class(tw("flex items-center gap-1"))
        .child(file_surface_button(
            previous,
            Icon::ChevronLeft,
            move || position.get() == 0,
            move || go(position.get_untracked().saturating_sub(1)),
        ))
        .child(text(label))
        .child(file_surface_button(
            next,
            Icon::ChevronRight,
            move || position.get() + 1 >= count(),
            move || go(position.get_untracked() + 1),
        ))
}

fn slide_pager(count: usize, at: Position) -> impl IntoElement {
    // The pager counts in `u32`; there are at most 500 slides.
    let position = signal(0_u32);
    view().app_class(tw(TOOLBAR)).child(pager(
        t("Previous slide"),
        t("Next slide"),
        move || {
            tr(
                "Slide {page} of {pages}",
                &[
                    ("page", Value::Int(i64::from(position.get()) + 1)),
                    ("pages", Value::Int(count as i64)),
                ],
            )
        },
        position,
        move || count as u32,
        move |next| {
            batch(|| {
                position.set(next);
                at.open(next as usize);
            });
        },
    ))
}

/// The pages inside a section: parts of a long text, or a sheet's rows and columns.
fn page_pager(kind: OfficeKind, sections: Rc<Vec<Section>>, at: Position) -> impl IntoElement {
    dynamic(move || {
        let section = sections.get(at.section.get())?.clone();
        let columns = section.columns.div_ceil(COLUMN_PAGE);
        if section.pages <= 1 && columns <= 1 {
            return None;
        }
        let pages = section.pages;
        let rows = section.rows;
        let width = section.columns;
        Some(untracked(|| {
            view()
                .app_class(tw(&cn([Some(TOOLBAR), Some("flex-wrap")])))
                .child((pages > 1).then(|| {
                    if kind == OfficeKind::Workbook {
                        pager(
                            t("Previous rows"),
                            t("Next rows"),
                            move || {
                                let first = at.page.get() * ROW_PAGE;
                                let number = crate::i18n::formats();
                                tr(
                                    "Rows {first}–{last} of {count}",
                                    &[
                                        (
                                            "first",
                                            Value::Text(number.decimal(f64::from(first + 1))),
                                        ),
                                        (
                                            "last",
                                            Value::Text(
                                                number.decimal(f64::from(
                                                    (first + ROW_PAGE).min(rows),
                                                )),
                                            ),
                                        ),
                                        ("count", Value::Text(number.decimal(f64::from(rows)))),
                                    ],
                                )
                            },
                            at.page,
                            move || pages,
                            move |next| at.page.set(next),
                        )
                        .into_element()
                    } else {
                        pager(
                            t("Previous part"),
                            t("Next part"),
                            move || {
                                tr(
                                    "Part {page} of {pages}",
                                    &[
                                        ("page", Value::Int(i64::from(at.page.get()) + 1)),
                                        ("pages", Value::Int(i64::from(pages))),
                                    ],
                                )
                            },
                            at.page,
                            move || pages,
                            move |next| at.page.set(next),
                        )
                        .into_element()
                    }
                }))
                .child((columns > 1).then(|| {
                    pager(
                        t("Previous columns"),
                        t("Next columns"),
                        move || {
                            let first = at.column.get() * COLUMN_PAGE;
                            let last = (first + COLUMN_PAGE).min(width);
                            tr(
                                "Columns {first}–{last}",
                                &[
                                    ("first", Value::Text(column_label(first as usize))),
                                    (
                                        "last",
                                        Value::Text(column_label(last.saturating_sub(1) as usize)),
                                    ),
                                ],
                            )
                        },
                        at.column,
                        move || columns,
                        move |next| at.column.set(next),
                    )
                }))
                .into_element()
        }))
    })
}

fn section_part(
    session: Arc<OfficeSession>,
    section: usize,
    page: u32,
    column: u32,
) -> impl IntoElement {
    let title = (session.outline.kind == OfficeKind::Presentation)
        .then(|| session.outline.sections.get(section))
        .flatten()
        .map(|slide| slide.title.clone())
        .filter(|title| !title.is_empty() && page == 0);
    let sheet_empty = session.outline.kind == OfficeKind::Workbook
        && session
            .outline
            .sections
            .get(section)
            .is_some_and(|sheet| sheet.rows == 0);
    let data = signal_with(None::<Result<Rc<Part>, String>>, SignalEquals::Never);
    watch(async move {
        data.try_set(Some(session.part(section, page, column).await.map(Rc::new)));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let data = data.get();
            let title = title.clone();
            untracked(|| match data {
                None => file_surface_loading().into_element(),
                Some(Err(message)) => failure(&message).into_element(),
                Some(Ok(part)) => match &*part {
                    Part::Blocks(blocks) => blocks_view(title, blocks).into_element(),
                    Part::Grid { .. } if sheet_empty => view()
                        .child(
                            text(t("This sheet is empty."))
                                .app_class(tw("p-6 text-xs text-muted-foreground")),
                        )
                        .into_element(),
                    Part::Grid {
                        first_row,
                        first_column,
                        rows,
                    } => {
                        let width = rows.first().map_or(0, Vec::len);
                        let header = (0..width)
                            .map(|column| column_label(*first_column as usize + column))
                            .collect();
                        grid(Some(header), rows.clone(), *first_row as usize).into_element()
                    }
                },
            })
        }))
}

fn blocks_view(title: Option<String>, blocks: &[Block]) -> impl IntoElement {
    let empty = title.is_none() && blocks.is_empty();
    scroll().app_class(tw("min-h-0 flex-1")).child(
        view()
            .app_class(tw("mx-auto flex w-full max-w-4xl flex-col gap-3 px-5 py-6"))
            .child(title.map(|title| text(title).app_class(tw("text-lg font-semibold"))))
            .child(empty.then(|| {
                text(t("There is no text to show here."))
                    .app_class(tw("text-sm text-muted-foreground"))
            }))
            .children(blocks.iter().map(block_view)),
    )
}

fn block_view(block: &Block) -> AnyElement {
    match block {
        Block::Heading { level, text: value } => text(value.clone())
            .select_text()
            .app_class(tw(match level {
                1 => "text-lg font-semibold",
                2 => "text-base font-semibold",
                _ => "text-sm font-semibold",
            }))
            .into_element(),
        Block::Paragraph(value) => text(value.clone())
            .select_text()
            .app_class(tw("text-sm leading-relaxed"))
            .into_element(),
        Block::Item { level, text: value } => view()
            .app_class(tw("flex gap-2 text-sm leading-relaxed"))
            .child(
                view()
                    .w(px(f32::from(*level) * 16.0))
                    .app_class(tw("shrink-0")),
            )
            .child(text(BULLET).app_class(tw("shrink-0 text-muted-foreground")))
            .child(
                text(value.clone())
                    .select_text()
                    .app_class(tw("min-w-0 flex-1")),
            )
            .into_element(),
        Block::Table(rows) => table_view(rows).into_element(),
    }
}

fn table_view(rows: &[Vec<String>]) -> impl IntoElement {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    scroll().horizontal().child(
        view()
            .w(px(columns as f32 * CELL_WIDTH))
            .app_class(tw(
                "flex flex-col border-t border-l border-border/60 text-xs",
            ))
            .children(rows.iter().map(|row| {
                view()
                    .app_class(tw("flex"))
                    .children((0..columns).map(|column| {
                        text(row.get(column).cloned().unwrap_or_default())
                            .w(px(CELL_WIDTH))
                            .app_class(tw(
                                "shrink-0 border-r border-b border-border/60 px-3 py-1.5",
                            ))
                    }))
            })),
    )
}
