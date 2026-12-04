//! Bounded archive and read-only SQLite inspection with a paged hex fallback.

use std::{collections::BTreeMap, fmt::Write as _, ops::Range, rc::Rc, sync::Arc};

use nsh_core::prelude::*;
use t3_client::{
    services::assets::format_attachment_size,
    workspace::project_files::{assets::AssetReadError, preview::BinaryKind},
};
use t3_contracts::project::ProjectReadFileResult;

use super::{
    archive::{Archive, Entry, Item, MAX_ENTRY_BYTES},
    asset_failure, asset_preview, file_surface_notice,
    isolate::{Helper, Opened, TOO_LONG, open_database},
    preview_table,
    sqlite::{PAGE_SIZE, Page},
    stop::{OPEN_LIMIT, guarded, limit},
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
    Database(Arc<Opened>),
}

impl Inspection {
    fn view(&self, len: usize) -> AnyElement {
        match self {
            Self::Archive(archive) => archive_view(archive.clone(), len).into_element(),
            Self::Database(db) => database_view(db.clone(), len).into_element(),
        }
    }
}

/// Opens an archive on the blocking pool under the open deadline, or a database where
/// `isolate` runs it.
async fn load(
    kind: BinaryKind,
    name: String,
    bytes: Arc<Vec<u8>>,
    helper: Helper,
) -> Result<Inspection, String> {
    match kind {
        BinaryKind::Archive => guarded(limit(OPEN_LIMIT), move |_| Archive::open(&name, bytes))
            .await
            .map_or_else(
                || Err(TOO_LONG.to_owned()),
                |archive| {
                    archive
                        .map(|archive| Inspection::Archive(Arc::new(archive)))
                        .map_err(|error| error.to_string())
                },
            ),
        BinaryKind::Sqlite => open_database(helper, bytes)
            .await
            .map(|database| Inspection::Database(Arc::new(database))),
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
    let helper = Helper::current();
    watch(async move {
        let result = load(kind, name, source, helper).await;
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

#[derive(Clone, Debug)]
struct ArchiveRow {
    name: String,
    path: String,
    directory: bool,
    /// The entry a file row opens; entries that share a name each keep their row.
    index: Option<usize>,
    unsafe_path: bool,
    size: usize,
}

fn archive_rows(archive: &Archive, folder: &str) -> Vec<ArchiveRow> {
    let mut folders = BTreeMap::<String, ArchiveRow>::new();
    let mut files = Vec::new();
    for (index, item) in archive.entries.iter().enumerate() {
        let Some(relative) = item
            .path
            .strip_prefix(folder)
            .filter(|path| !path.is_empty())
        else {
            continue;
        };
        let (name, directory) = match relative.split_once('/') {
            Some((name, _)) => (name, true),
            None => (relative, matches!(item.entry, Entry::Directory)),
        };
        if !directory {
            files.push(ArchiveRow {
                name: name.to_owned(),
                path: item.path.clone(),
                directory,
                index: Some(index),
                unsafe_path: item.unsafe_path,
                size: item.entry.size(),
            });
            continue;
        }
        let row = folders
            .entry(name.to_owned())
            .or_insert_with(|| ArchiveRow {
                name: name.to_owned(),
                path: format!("{folder}{name}"),
                directory,
                index: None,
                unsafe_path: false,
                size: 0,
            });
        row.unsafe_path |= item.unsafe_path;
        row.size += item.entry.size();
    }
    files.sort_by(|a, b| a.name.cmp(&b.name).then(a.index.cmp(&b.index)));
    folders.into_values().chain(files).collect()
}

fn row_label(row: &ArchiveRow) -> String {
    let name = if row.name.is_empty() { "/" } else { &row.name };
    if row.unsafe_path {
        format!("⚠ {name}")
    } else {
        name.to_owned()
    }
}

fn archive_view(archive: Arc<Archive>, len: usize) -> impl IntoElement {
    let folder = signal(String::new());
    let selected = signal(None::<usize>);
    let count = archive.entries.len();
    let flagged = archive.entries.iter().any(|item| item.unsafe_path);
    let titles = archive.clone();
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
                    selected.get().map_or_else(|| folder.with(|folder| {
                        if folder.is_empty() { t("Archive contents") } else { folder.clone() }
                    }), |index| titles.entries[index].path.clone())
                }).app_class(tw("min-w-0 flex-1 truncate")))
                .child(text(tr("{count} entries", &[("count", Value::Int(count as i64))]))
                    .app_class(tw("shrink-0 text-muted-foreground")))
                .child(text(format_attachment_size(len as u64))
                    .app_class(tw("shrink-0 text-muted-foreground"))),
        )
        .child(flagged.then(|| {
            file_surface_notice(t(
                "Some entry names contain .. or an absolute path. They are marked ⚠ and nothing is extracted.",
            ))
        }))
        .child(dynamic(move || {
            let picked = selected.get();
            let path = folder.get();
            untracked(|| {
                if let Some(picked) = picked {
                    return archive_entry(&archive, picked);
                }
                let rows = Rc::new(archive_rows(&archive, &path));
                if rows.is_empty() {
                    return asset_failure(t("This folder is empty.")).into_element();
                }
                virtual_list(rows.len(), move |at| {
                    // A cell shows other rows as the list recycles it, so its button is made
                    // again for each row it shows (a button's name is fixed when it is made).
                    let rows = rows.clone();
                    view()
                        .app_class(tw("flex items-center gap-2 border-b border-border/60 px-2 text-xs"))
                        .child(dynamic(move || {
                            let row = rows.get(at.index())?.clone();
                            Some(untracked(move || {
                                let path = row.path.clone();
                                let directory = row.directory;
                                let index = row.index;
                                let label = row_label(&row);
                                view()
                                    .app_class(tw("flex min-w-0 flex-1 items-center gap-2"))
                                    .child(button(
                                        ButtonContent::Custom {
                                            label: label.clone(),
                                            child: text(label).app_class(tw("truncate")).into_element(),
                                        },
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        || false,
                                        move || {
                                            if directory {
                                                folder.set(format!("{path}/"));
                                            } else {
                                                selected.set(index);
                                            }
                                        },
                                    ))
                                    .child(text(format_attachment_size(row.size as u64))
                                        .app_class(tw("ml-auto shrink-0 px-2 text-muted-foreground")))
                                    .into_element()
                            }))
                        }))
                })
                .test_id("archive-entries")
                .label(t("Archive entries"))
                .app_class(tw("min-h-0 flex-1"))
                .into_element()
            })
        }))
}

fn archive_entry(archive: &Archive, index: usize) -> AnyElement {
    let Some(Item {
        path,
        entry: Entry::File { data, range },
        ..
    }) = archive.entries.get(index)
    else {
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
                computed(|| None),
            ))
            .into_element();
    }
    hex_view(data.clone(), range.clone()).into_element()
}

fn database_view(db: Arc<Opened>, len: usize) -> impl IntoElement {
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
                let table = &caption.tables[table.get()];
                let count = table.count;
                let start = page.get() * PAGE_SIZE;
                let number = crate::i18n::formats();
                if count == 0 {
                    t("0 rows")
                } else {
                    let total = number.decimal(count as f64);
                    tr("{first}–{last} of {count}", &[
                        ("first", Value::Text(number.decimal((start + 1) as f64))),
                        ("last", Value::Text(number.decimal((start + PAGE_SIZE).min(count) as f64))),
                        ("count", Value::Text(if table.count_is_capped() { format!("{total}+") } else { total })),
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

fn database_page(db: Arc<Opened>, table: usize, page: usize) -> impl IntoElement {
    let data = signal_with(None::<Result<Rc<Page>, String>>, SignalEquals::Never);
    watch(async move {
        data.try_set(Some(db.page(table, page).await.map(Rc::new)));
    });
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(dynamic(move || {
            let data = data.get();
            untracked(|| match data {
                None => file_surface_loading().into_element(),
                Some(Err(message)) => asset_failure(t(&message)).into_element(),
                Some(Ok(data)) => {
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

#[cfg(test)]
mod tests {
    use super::{super::archive::fixtures::tar, *};

    #[test]
    fn archive_rows_keep_colliding_files_and_mark_traversal_names() {
        let archive = Archive::open(
            "a.tar",
            Arc::new(tar(&[
                ("dup", b'0', b"first"),
                ("../up/f", b'0', b"u"),
                ("dup", b'0', b"second!"),
                ("sub/x", b'0', b"x"),
            ])),
        )
        .expect("archive");
        let rows = archive_rows(&archive, "");
        let listed = rows
            .iter()
            .map(|row| (row_label(row), row.directory, row.index, row.size))
            .collect::<Vec<_>>();
        assert_eq!(
            listed,
            [
                ("\u{26a0} ..".to_owned(), true, None, 1),
                ("sub".to_owned(), true, None, 1),
                ("dup".to_owned(), false, Some(0), 5),
                ("dup".to_owned(), false, Some(2), 7),
            ]
        );
        let inside = archive_rows(&archive, "../");
        assert_eq!(inside.len(), 1);
        assert_eq!(row_label(&inside[0]), "\u{26a0} up");
    }
}
