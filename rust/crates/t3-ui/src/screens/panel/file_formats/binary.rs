//! Bounded archive and read-only SQLite inspection with a paged hex fallback.

use std::{collections::BTreeMap, fmt::Write as _, ops::Range, rc::Rc, sync::Arc};

use nsh_core::prelude::*;
use t3_client::{
    services::assets::format_attachment_size,
    workspace::project_files::{assets::AssetReadError, preview::BinaryKind},
};
use t3_contracts::project::ProjectReadFileResult;

use super::{
    archive::{Archive, Entry, MAX_ENTRY_BYTES},
    asset_failure, asset_preview, background, file_surface_notice, preview_table,
    sqlite::{Database, PAGE_SIZE, Page},
};
use crate::{
    i18n::{Value, t, tr},
    runtime::{Shared, tasks::watch},
    screens::panel::file_viewer::{
        PreviewAsset, file_surface_button, file_surface_loading, file_surface_toggle,
        read_only_source_preview,
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
    },
};

pub(super) const MAX_BYTES: usize = 50 * 1024 * 1024;
const PAGE_BYTES: usize = 256;
const ROW_BYTES: usize = 8;
const MAX_ENTRY_TEXT_BYTES: usize = 1024 * 1024;

enum Inspection {
    Archive(Arc<Archive>),
    Database(Arc<Database>),
}

impl Inspection {
    fn load(kind: BinaryKind, name: &str, bytes: Arc<Vec<u8>>) -> Result<Self, String> {
        match kind {
            BinaryKind::Archive => Archive::open(name, bytes)
                .map(|archive| Self::Archive(Arc::new(archive)))
                .map_err(|error| error.to_string()),
            BinaryKind::Sqlite => Database::open(&bytes)
                .map(|database| Self::Database(Arc::new(database)))
                .map_err(|error| error.to_string()),
        }
    }

    fn view(&self, len: usize) -> AnyElement {
        match self {
            Self::Archive(archive) => archive_view(archive.clone(), len).into_element(),
            Self::Database(db) => database_view(db.clone(), len).into_element(),
        }
    }
}

pub(crate) fn binary_preview(
    asset: PreviewAsset,
    name: String,
    kind: Option<BinaryKind>,
) -> impl IntoElement {
    asset_preview(asset, MAX_BYTES, move |result| match result {
        Ok(bytes) if bytes.is_empty() => asset_failure(t("The file is empty.")).into_element(),
        Ok(bytes) => match kind {
            Some(kind) => inspect(bytes, name.clone(), kind).into_element(),
            None => {
                let end = bytes.len();
                hex_view(bytes, 0..end).into_element()
            }
        },
        Err(AssetReadError::TooLarge) => {
            asset_failure(t("Preview limited to files under 50 MB.")).into_element()
        }
        Err(AssetReadError::Unavailable) => {
            asset_failure(t("The file could not be loaded. Close it and try again.")).into_element()
        }
    })
}

fn inspect(bytes: Arc<Vec<u8>>, name: String, kind: BinaryKind) -> impl IntoElement {
    let state = signal_with(None::<Result<Rc<Inspection>, String>>, SignalEquals::Never);
    let raw = signal(false);
    let len = bytes.len();
    let source = bytes.clone();
    watch(async move {
        let result = background(move || Inspection::load(kind, &name, source))
            .await
            .unwrap_or_else(|| Err("Could not preview this file.".to_owned()));
        state.try_set(Some(result.map(Rc::new)));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(when(
            move || state.with(|value| matches!(value, Some(Ok(_)))),
            move || {
                view()
                    .app_class(tw(
                        "flex shrink-0 justify-end border-b border-border/60 px-3",
                    ))
                    .child(file_surface_toggle(
                        computed(move || raw.get()),
                        |on| t(if on { "Show inspection" } else { "Show hex" }),
                        |on| if on { Icon::Eye } else { Icon::CodeXml },
                        move || raw.update(|raw| *raw = !*raw),
                    ))
            },
        ))
        .child(dynamic(move || {
            let result = state.get();
            let raw = raw.get();
            let bytes = bytes.clone();
            untracked(|| match result {
                None => file_surface_loading().into_element(),
                Some(Ok(inspection)) if !raw => inspection.view(len),
                Some(Ok(_)) => hex_view(bytes, 0..len).into_element(),
                Some(Err(message)) => view()
                    .app_class(tw("flex min-h-0 flex-1 flex-col"))
                    .child(file_surface_notice(t(&message)))
                    .child(hex_view(bytes, 0..len))
                    .into_element(),
            })
        }))
}

#[derive(Clone)]
struct ArchiveRow {
    name: String,
    path: String,
    directory: bool,
    size: usize,
}

fn archive_rows(archive: &Archive, folder: &str) -> Vec<ArchiveRow> {
    let mut rows = BTreeMap::<(bool, String), ArchiveRow>::new();
    for (path, entry) in &archive.entries {
        let Some(relative) = path.strip_prefix(folder).filter(|path| !path.is_empty()) else {
            continue;
        };
        let (name, directory) = match relative.split_once('/') {
            Some((name, _)) => (name, true),
            None => (relative, matches!(entry, Entry::Directory)),
        };
        let row = rows
            .entry((!directory, name.to_owned()))
            .or_insert_with(|| ArchiveRow {
                name: name.to_owned(),
                path: format!("{folder}{name}"),
                directory,
                size: 0,
            });
        row.size += entry.size();
    }
    rows.into_values().collect()
}

fn archive_view(archive: Arc<Archive>, len: usize) -> impl IntoElement {
    let folder = signal(String::new());
    let selected = signal(None::<String>);
    let count = archive.entries.len();
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(
            view().app_class(tw("flex min-h-10 shrink-0 items-center gap-2 border-b border-border/60 px-3 text-xs"))
                .child(when(move || selected.with(Option::is_some), move || {
                    file_surface_button(t("Back to archive"), Icon::ChevronLeft, || false, move || selected.set(None))
                }))
                .child(when(move || selected.with(Option::is_none), move || {
                    file_surface_button(t("Parent folder"), Icon::ChevronLeft, move || folder.with(String::is_empty), move || {
                        folder.update(|path| {
                            path.pop();
                            path.truncate(path.rfind('/').map_or(0, |index| index + 1));
                        });
                    })
                }))
                .child(text(move || {
                    selected.get().unwrap_or_else(|| folder.with(|folder| {
                        if folder.is_empty() { t("Archive contents") } else { folder.clone() }
                    }))
                }).app_class(tw("min-w-0 flex-1 truncate")))
                .child(text(tr("{count} entries", &[("count", Value::Int(count as i64))]))
                    .app_class(tw("shrink-0 text-muted-foreground")))
                .child(text(format_attachment_size(len as u64))
                    .app_class(tw("shrink-0 text-muted-foreground"))),
        )
        .child(dynamic(move || {
            let picked = selected.get();
            let path = folder.get();
            untracked(|| {
                if let Some(picked) = picked {
                    return archive_entry(&archive, &picked);
                }
                let rows = Rc::new(archive_rows(&archive, &path));
                if rows.is_empty() {
                    return asset_failure(t("This folder is empty.")).into_element();
                }
                virtual_list(rows.len(), move |at| {
                    let row = &rows[at.index()];
                    let path = row.path.clone();
                    let directory = row.directory;
                    view()
                        .app_class(tw("flex items-center gap-2 border-b border-border/60 px-2 text-xs"))
                        .child(button(
                            ButtonContent::Custom {
                                label: row.name.clone(),
                                child: text(row.name.clone()).app_class(tw("truncate")).into_element(),
                            },
                            ButtonVariant::Ghost,
                            ButtonSize::Sm,
                            || false,
                            move || {
                                if directory {
                                    folder.set(format!("{path}/"));
                                } else {
                                    selected.set(Some(path.clone()));
                                }
                            },
                        ))
                        .child(text(format_attachment_size(row.size as u64))
                            .app_class(tw("ml-auto shrink-0 px-2 text-muted-foreground")))
                })
                .label(t("Archive entries"))
                .app_class(tw("min-h-0 flex-1"))
                .into_element()
            })
        }))
}

fn archive_entry(archive: &Archive, path: &str) -> AnyElement {
    let Some(Entry::File { data, range }) = archive.entries.get(path) else {
        return asset_failure(t("This archive entry is unavailable.")).into_element();
    };
    let bytes = &data[range.clone()];
    if bytes.len() > MAX_ENTRY_BYTES {
        return asset_failure(t("Entry previews are limited to 10 MB.")).into_element();
    }
    if bytes.is_empty() {
        return asset_failure(t("The file is empty.")).into_element();
    }
    if let Some((mime, width, height)) = super::image::raster_info(bytes) {
        let data_url = t3_client::workspace::project_files::assets::preview_data_url(mime, bytes);
        return super::image::preview_image_content(data_url, path, (width, height)).into_element();
    }
    let text = std::str::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains('\0'));
    if let Some(text) = text {
        let end = text.floor_char_boundary(text.len().min(MAX_ENTRY_TEXT_BYTES));
        let truncated = end < text.len();
        let file = Shared(Rc::new(ProjectReadFileResult {
            relative_path: path.to_owned(),
            contents: text[..end].to_owned(),
            byte_length: text.len() as u64,
            truncated,
            exists: None,
        }));
        return view()
            .app_class(tw("flex min-h-0 flex-1 flex-col"))
            .child(truncated.then(|| file_surface_notice(t("Preview limited to the first 1 MB."))))
            .child(read_only_source_preview(
                path.to_owned(),
                file,
                computed(|| false),
                None,
            ))
            .into_element();
    }
    hex_view(data.clone(), range.clone()).into_element()
}

fn database_view(db: Arc<Database>, len: usize) -> impl IntoElement {
    let table = signal(0_usize);
    let page = signal(0_usize);
    let labels = db.clone();
    let caption = db.clone();
    let pages = db.clone();
    view().app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(scroll().horizontal().child(
            view().app_class(tw("flex shrink-0 items-center gap-1 border-b border-border/60 px-3"))
                .children(labels.tables.iter().enumerate().map(|(index, item)| {
                    file_surface_toggle(
                        computed(move || table.get() == index),
                        {
                            let name = item.name.clone();
                            move |_| name.clone()
                        },
                        |_| Icon::Table2,
                        move || {
                            batch(|| {
                                table.set(index);
                                page.set(0);
                            });
                        },
                    )
                })),
        ))
        .child(view().app_class(tw("flex shrink-0 items-center gap-2 border-b border-border/60 px-3 py-1 text-xs text-muted-foreground"))
            .child(file_surface_button(t("Previous rows"), Icon::ChevronLeft, move || page.get() == 0, move || page.update(|page| *page = page.saturating_sub(1))))
            .child(text(move || {
                let count = caption.tables[table.get()].count;
                let start = page.get() * PAGE_SIZE;
                let number = crate::i18n::formats();
                if count == 0 {
                    t("0 rows")
                } else {
                    tr("{first}–{last} of {count}", &[
                        ("first", Value::Text(number.decimal((start + 1) as f64))),
                        ("last", Value::Text(number.decimal((start + PAGE_SIZE).min(count) as f64))),
                        ("count", Value::Text(number.decimal(count as f64))),
                    ])
                }
            }))
            .child(file_surface_button(t("Next rows"), Icon::ChevronRight, move || (page.get() + 1) * PAGE_SIZE >= pages.tables[table.get()].count, move || page.update(|page| *page += 1)))
            .child(text(format_attachment_size(len as u64)).app_class(tw("ml-auto"))))
        .child(file_surface_notice(t("Read-only. Up to 50 columns and 1,024 characters per cell. Blob contents are omitted.")))
        .child(dynamic(move || {
            let (table, page) = (table.get(), page.get());
            untracked(|| database_page(db.clone(), table, page))
        }))
}

fn database_page(db: Arc<Database>, table: usize, page: usize) -> impl IntoElement {
    let data = signal_with(None::<Option<Rc<Page>>>, SignalEquals::Never);
    watch(async move {
        let page = background(move || db.page(table, page))
            .await
            .and_then(Result::ok);
        data.try_set(Some(page.map(Rc::new)));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let data = data.get();
            untracked(|| match data {
                None => file_surface_loading().into_element(),
                Some(None) => asset_failure(t("This table is unavailable.")).into_element(),
                Some(Some(data)) => {
                    preview_table(Some(data.columns.clone()), data.rows.clone()).into_element()
                }
            })
        }))
}

fn hex_view(bytes: Arc<Vec<u8>>, range: Range<usize>) -> impl IntoElement {
    let pages = range.len().div_ceil(PAGE_BYTES);
    let page = signal(0_usize);
    let size = t3_client::services::assets::format_attachment_size(range.len() as u64);
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(
            view()
                .app_class(tw("flex min-h-10 shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border/60 px-3 py-1 text-xs text-muted-foreground"))
                .child(text(size))
                .child(
                    view()
                        .app_class(tw("flex items-center gap-1"))
                        .child(file_surface_button(t("Previous page"), Icon::ChevronLeft, move || page.get() == 0, move || page.update(|p| *p = p.saturating_sub(1))))
                        .child(text(move || tr("Page {page} of {pages}", &[
                            ("page", Value::Text((page.get() + 1).to_string())),
                            ("pages", Value::Text(pages.to_string())),
                        ])))
                        .child(file_surface_button(t("Next page"), Icon::ChevronRight, move || page.get() + 1 == pages, move || page.update(|p| *p = (*p + 1).min(pages - 1)))),
                ),
        )
        .child(
            scroll()
                .app_class(tw("min-h-0 flex-1"))
                .child(text(move || {
                    let start = page.get() * PAGE_BYTES;
                    let end = (start + PAGE_BYTES).min(range.len());
                    format_hex(&bytes[range.start + start..range.start + end], start)
                }).app_class(tw("p-3 font-mono text-xs"))),
        )
}

fn format_hex(bytes: &[u8], start: usize) -> String {
    let mut output = String::new();
    for (row, chunk) in bytes.chunks(ROW_BYTES).enumerate() {
        if row > 0 {
            output.push('\n');
        }
        let _ = write!(output, "{:08X}  ", start + row * ROW_BYTES);
        for index in 0..ROW_BYTES {
            if let Some(byte) = chunk.get(index) {
                let _ = write!(output, "{byte:02X} ");
            } else {
                output.push_str("   ");
            }
        }
        output.push(' ');
        for &byte in chunk {
            output.push(if (b' '..=b'~').contains(&byte) {
                char::from(byte)
            } else {
                '.'
            });
        }
    }
    output
}
