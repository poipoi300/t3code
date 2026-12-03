//! The helper process that parses untrusted fonts, databases, office documents and PDFs, and
//! the host's side of starting it.
//!
//! The preview cannot stop ttf-parser or SQLite once they run, and no check made before them can
//! be trusted to predict their work (review round 2: three fonts under 3 KB and a 28 KB database
//! kept a core busy after the viewer gave up). So the parse runs here, in a copy of the app's own
//! executable started with [`HELPER_FLAG`], and [`t3_platform::isolated`] kills it at the
//! deadline or when the viewer closes. Shells call [`run_preview_helper_if_requested`] first thing
//! in `main`; it does nothing in an ordinary start.
//!
//! This is a resource boundary and not a sandbox: the helper has the app's privileges.

use std::{
    ffi::OsStr,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use t3_platform::isolated::{self, Context, Launcher, Limits};

use super::{
    font::{Mode, Raw},
    office::{self, OfficeError},
    pdf_page::PdfError,
    sqlite::{self, Database, DatabaseError},
    stop::Stop,
    wire::{self, Request},
};

/// The first argument of a helper start.
pub const HELPER_FLAG: &str = "--t3-preview-helper";
/// The address space the helper may map beyond the executable and libraries it starts with.
/// The largest request is a 50 MB database held twice, and SQLite is held to [`SQLITE_HEAP`] by
/// its own limit, so this is room and not a target. The PDF rasterizer has no limit of its own
/// and can reach this one, so hosts keep few of its helpers and ask only where it is enforced,
/// and a helper that finds the limit is not in force draws no PDF.
const MEMORY: u64 = 2 * 1024 * 1024 * 1024;
/// What SQLite may allocate for one database in the helper.
const SQLITE_HEAP: i64 = 768 * 1024 * 1024;

/// Set once this executable's `main` has called [`run_preview_helper_if_requested`].
static ANSWERS_HELPER_STARTS: AtomicBool = AtomicBool::new(false);

/// How to start a helper from the running executable: only where this host can start processes
/// and the executable has shown that it answers a helper start. One that has not (a generated
/// packaging runner) would run the whole app a second time. A test or a shell with another
/// executable provides its own launcher through [`PreviewHelper`].
pub(super) fn default_launcher() -> Option<Launcher> {
    let desktop = cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    ));
    (desktop && ANSWERS_HELPER_STARTS.load(Ordering::Relaxed))
        .then(|| Launcher::current_exe([HELPER_FLAG]).ok())
        .flatten()
}

/// What starts the preview's helper process. A shell whose executable cannot be started again
/// (or a test) provides it as context; otherwise the app's own executable is used, if it called
/// [`run_preview_helper_if_requested`].
#[derive(Clone, Debug)]
pub struct PreviewHelper(pub Launcher);

/// When this process was started as a helper, serves its requests and exits; otherwise notes
/// that this executable can be started as one, and returns. Call it first in `main`, before the
/// window, the server or anything else starts: a helper started into the full app would open a
/// second window. Without this call previews run in the app's own process, restricted to what is
/// bounded there.
pub fn run_preview_helper_if_requested() {
    if std::env::args_os().nth(1).as_deref() != Some(OsStr::new(HELPER_FLAG)) {
        ANSWERS_HELPER_STARTS.store(true, Ordering::Relaxed);
        return;
    }
    std::process::exit(serve());
}

/// Serves helper requests on this process's standard input and output until the host closes
/// them, and returns the exit code. For a binary that is not started with [`HELPER_FLAG`], such
/// as a test harness the tests start again as the helper; shells call
/// [`run_preview_helper_if_requested`].
pub fn serve_preview_helper() -> i32 {
    serve()
}

pub(super) fn serve() -> i32 {
    serve_within(Limits {
        memory_bytes: Some(MEMORY),
    })
}

/// [`serve`] under `limits`; a test takes the memory limit away.
pub(super) fn serve_within(limits: Limits) -> i32 {
    sqlite::limit_heap(SQLITE_HEAP);
    let mut held = Held::default();
    let result = isolated::serve(limits, |request, context| {
        handle(&mut held, request, context)
    });
    i32::from(result.is_err())
}

/// What a helper keeps open between requests.
#[derive(Default)]
pub(super) struct Held {
    database: Option<Arc<Database>>,
    document: Option<office::Document>,
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
    pdf: Option<super::pdf::Document>,
}

/// Answers one request. The deadline is the host's: the work stops at it by itself where it can,
/// and the host kills the process where it cannot.
fn handle(held: &mut Held, request: &[u8], context: Context) -> Vec<u8> {
    let stop = Stop::after(context.deadline);
    let database = &mut held.database;
    match wire::parse_request(request) {
        Some(Request::Font { precheck, bytes }) => {
            wire::font_reply(&Raw::decode(bytes, &stop, Mode::Helper { precheck }))
        }
        Some(Request::Open { bytes }) => {
            *database = None;
            match Database::open_isolated(bytes, &stop) {
                Ok(opened) => {
                    let reply = wire::open_reply(&Ok(&opened.tables));
                    *database = Some(Arc::new(opened));
                    reply
                }
                Err(error) => wire::open_reply(&Err(error)),
            }
        }
        Some(Request::Page { table, page }) => {
            let reply = database
                .as_ref()
                .map_or(Err(DatabaseError::TableUnavailable), |db| {
                    db.page(table, page, &stop)
                });
            wire::page_reply(&reply)
        }
        Some(Request::OfficeOpen { kind, bytes }) => {
            held.document = None;
            let opened = office::Document::open(kind, bytes, office::Limits::HELPER, &stop);
            let reply = wire::outline_reply(opened.as_ref().map(|document| &document.outline));
            held.document = opened.ok();
            reply
        }
        Some(Request::OfficePart {
            section,
            page,
            column_page,
        }) => wire::part_reply(
            held.document
                .as_ref()
                .and_then(|document| document.part(section, page, column_page))
                .ok_or(OfficeError::Damaged),
        ),
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        Some(Request::PdfOpen { bytes }) => {
            held.pdf = None;
            // The rasterizer bounds nothing itself (`pdf`): without the memory limit the file
            // is not even parsed. The host asks only where the OS enforces one, but a sandbox
            // can refuse it, which shows only here.
            let opened = if context.memory_limited {
                super::pdf::Document::open(bytes)
            } else {
                Err(PdfError::NoMemoryLimit)
            };
            let reply = wire::pdf_reply(opened.as_ref().map(super::pdf::Document::pages));
            held.pdf = opened.ok();
            reply
        }
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        Some(Request::PdfPage { page }) => wire::pdf_page_reply(
            held.pdf
                .as_ref()
                .ok_or(PdfError::Page)
                .and_then(|pdf| pdf.render(page))
                .as_ref(),
        ),
        #[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
        Some(Request::PdfText { page }) => wire::pdf_text_reply(
            held.pdf
                .as_ref()
                .ok_or(PdfError::Page)
                .and_then(|pdf| pdf.text(page))
                .as_ref(),
        ),
        // No mobile host starts a helper, so none is asked for a PDF.
        #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
        Some(Request::PdfOpen { .. } | Request::PdfPage { .. } | Request::PdfText { .. }) => {
            wire::pdf_reply(Err(&PdfError::Damaged))
        }
        #[cfg(test)]
        Some(Request::Sql { statement }) => {
            let reply = database
                .as_ref()
                .ok_or(DatabaseError::TableUnavailable)
                .and_then(|db| db.count_rows(&String::from_utf8_lossy(statement), &stop));
            match reply {
                Ok(count) => count.to_le_bytes().to_vec(),
                Err(_) => Vec::new(),
            }
        }
        None => Vec::new(),
    }
}
