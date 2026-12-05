//! Where a preview parses an untrusted font, database or document.
//!
//! On a desktop host that is a helper process the host kills at the deadline and when the viewer
//! closes (`helper`, `t3_platform::isolated`): nothing the file does to the parser can outlive
//! either. Anywhere else (WebAssembly, mobile, or an executable that does not start helpers) the
//! parse runs in this process, and nothing can kill it there, so only what is bounded without
//! help is parsed: TrueType outlines up to 2 MB, and databases up to 8 MB. For those, SQLite's
//! per-connection limits bound what it compiles and how long one value may be (no longer than
//! the file), the file's generated-column expressions are not run, and its progress handler stops
//! a statement's loops (`sqlite`). Total memory has no limit of its own there: a page can hold
//! 50 values of the file's size, and an open connection its parsed schema, about 60 times the
//! schema text. Everything else is refused with a message that names the desktop app. The
//! TypeScript reference terminated a web worker; this client has no worker to terminate, and a
//! size limit alone does not help (the review's fonts are 2 KB).
//!
//! Documents follow the same split. The office readers are this crate's own and bounded in
//! themselves (`office`), so in process they run under smaller limits: files up to 2 MB that
//! inflate to at most 8 MB. A PDF is drawn only in a helper held to its memory limit: its
//! rasterizer neither polls a stop nor bounds what it allocates (`pdf`), so without such a
//! helper it is refused. That is so on WebAssembly and mobile, on macOS and Windows, where
//! the helper's limit is not enforced (`isolated::memory_limit_enforced`), and in a sandbox
//! that refuses the limit, which the helper finds out and reports.

use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::{sync::LazyLock, time::Duration};

#[cfg(not(target_arch = "wasm32"))]
use super::sqlite::DatabaseError;
use super::{
    font::{FontSpecimen, Mode, Raw, Refusal},
    office::{Document, Limits, OfficeError, OfficeKind, Outline, Part},
    pdf_page::{PageImage, PageWords},
    sqlite::{Database, Page, Table},
    stop::{OPEN_LIMIT, PAGE_LIMIT, guarded, limit},
};
#[cfg(not(target_arch = "wasm32"))]
use super::{
    helper::{PreviewHelper, default_launcher},
    pdf_page::PdfError,
    wire,
};
#[cfg(not(target_arch = "wasm32"))]
use t3_platform::isolated::{self, CallError, Launcher, Payload, Slots, Worker};

pub(super) const TOO_LONG: &str = "This file took too long to preview. Close it and try again.";
#[cfg(not(target_arch = "wasm32"))]
const UNREADABLE: &str = "The database is damaged or unsupported.";
/// A font or database that only a helper process may parse, and there is none.
#[cfg(target_arch = "wasm32")]
pub(super) const FONT_NEEDS_HELPER: &str = "This font needs the desktop app to preview.";
#[cfg(not(target_arch = "wasm32"))]
pub(super) const FONT_NEEDS_HELPER: &str = "This font can't be previewed here.";
#[cfg(target_arch = "wasm32")]
const DATABASE_NEEDS_HELPER: &str = "Databases over 8 MB can only be previewed in the desktop app.";
#[cfg(not(target_arch = "wasm32"))]
const DATABASE_NEEDS_HELPER: &str = "Databases over 8 MB can't be previewed here.";
#[cfg(target_arch = "wasm32")]
const DOCUMENT_NEEDS_HELPER: &str =
    "Documents this large or complex can only be previewed in the desktop app.";
#[cfg(not(target_arch = "wasm32"))]
const DOCUMENT_NEEDS_HELPER: &str = "Documents this large or complex can't be previewed here.";
#[cfg(target_arch = "wasm32")]
const PDF_NEEDS_HELPER: &str = "PDFs need the desktop app to preview.";
#[cfg(not(target_arch = "wasm32"))]
const PDF_NEEDS_HELPER: &str = "PDFs can't be previewed here.";
#[cfg(not(target_arch = "wasm32"))]
const DOCUMENT_TOO_LONG: &str = "This document took too long to preview. Open it in another app.";
#[cfg(not(target_arch = "wasm32"))]
const PDF_TOO_LONG: &str = "This PDF took too long to load. Try again.";
/// TS PdfViewer.tsx: a search that fails without its own message.
#[cfg(not(target_arch = "wasm32"))]
const PDF_FIND_FAILED: &str = "Could not search this PDF.";
/// No PDF helper came free in time: nothing is known about this file.
#[cfg(not(target_arch = "wasm32"))]
const PDF_BUSY: &str = "Another PDF preview is still working. Try again when it finishes.";
/// Databases the preview parses in its own process are at most this large.
const INLINE_DATABASE_BYTES: usize = 8 * 1024 * 1024;
/// PDF helpers alive at once. A few hundred bytes can make one map all that its memory limit
/// allows (2 GiB), so PDF previews open together take turns instead of each holding that much:
/// an idle helper is ended to make room and reopens its file for its next page.
#[cfg(not(target_arch = "wasm32"))]
const PDF_HELPERS: usize = 1;

/// What starts a helper, read where the preview is built (context is not readable later).
#[derive(Clone)]
pub(super) struct Helper {
    #[cfg(not(target_arch = "wasm32"))]
    launcher: Option<Launcher>,
    /// Whether the OS holds a helper to its memory limit.
    #[cfg(not(target_arch = "wasm32"))]
    memory_limited: bool,
    /// What PDF helpers are counted against, apart from the other previews'.
    #[cfg(not(target_arch = "wasm32"))]
    pdf_slots: Arc<Slots>,
    /// How long a PDF may take to open, and one of its pages to draw. Waiting for a helper is
    /// bounded by the same again.
    #[cfg(not(target_arch = "wasm32"))]
    pdf_open_limit: Duration,
    #[cfg(not(target_arch = "wasm32"))]
    pdf_page_limit: Duration,
}

impl Helper {
    pub(super) fn current() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use nsh_core::prelude::use_context;

            Self::with(
                use_context::<PreviewHelper>()
                    .map(|PreviewHelper(launcher)| launcher)
                    .or_else(default_launcher),
            )
        }
        #[cfg(target_arch = "wasm32")]
        Self {}
    }

    /// What every preview of this process is built with: they share one set of PDF slots.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn with(launcher: Option<Launcher>) -> Self {
        static PDF_SLOTS: LazyLock<Arc<Slots>> = LazyLock::new(|| Slots::new(PDF_HELPERS));
        Self {
            launcher,
            memory_limited: isolated::memory_limit_enforced(),
            pdf_slots: PDF_SLOTS.clone(),
            pdf_open_limit: limit(OPEN_LIMIT),
            pdf_page_limit: limit(PAGE_LIMIT),
        }
    }

    /// A helper started by `launcher`, as a shell or test provides one, with PDF slots of its
    /// own so that tests running together do not wait for each other.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn provided(launcher: Launcher) -> Self {
        Self {
            pdf_slots: Slots::new(PDF_HELPERS),
            ..Self::with(Some(launcher))
        }
    }

    /// As on an OS that does not hold a helper to its memory limit.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn on(mut self, os: &str) -> Self {
        self.memory_limited = isolated::memory_limit_enforced_on(os);
        self
    }

    /// With less than the usual time for a PDF to open, so that a test need not wait it out.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn opening_within(mut self, limit: Duration) -> Self {
        self.pdf_open_limit = limit;
        self
    }

    /// The same for drawing a page.
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn drawing_within(mut self, limit: Duration) -> Self {
        self.pdf_page_limit = limit;
        self
    }

    /// What may draw a PDF: a helper held to its memory limit. The rasterizer bounds nothing
    /// itself (`pdf`), so without that limit a few hundred bytes can take all of the machine's
    /// memory before the deadline.
    #[cfg(not(target_arch = "wasm32"))]
    fn pdf_launcher(&self) -> Option<Launcher> {
        let launcher = self.launcher.as_ref().filter(|_| self.memory_limited)?;
        Some(launcher.clone().slots(self.pdf_slots.clone()))
    }

    /// Whether `message` (from [`open_pdf`]) says no PDF can be previewed here: a refusal, which
    /// trying again does not change, rather than a failure of this file.
    pub(super) fn pdf_refused(message: &str) -> bool {
        message == PDF_NEEDS_HELPER
    }

    /// Why no PDF can be previewed here, where that is known before the file is fetched.
    pub(super) fn pdf_refusal(&self) -> Option<&'static str> {
        #[cfg(not(target_arch = "wasm32"))]
        let drawable = self.pdf_launcher().is_some();
        #[cfg(target_arch = "wasm32")]
        let drawable = false;
        (!drawable).then_some(PDF_NEEDS_HELPER)
    }
}

pub(super) enum FontOutcome {
    Specimen(Arc<FontSpecimen>),
    Damaged,
    TooLong,
    NeedsHelper,
}

pub(super) async fn load_font(helper: Helper, bytes: Arc<Vec<u8>>) -> FontOutcome {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(launcher) = helper.launcher.clone()
        && let Some(outcome) = helper_font(launcher, bytes.clone()).await
    {
        return outcome;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = helper;
    match guarded(limit(OPEN_LIMIT), move |stop| {
        Raw::decode(&bytes, &stop, Mode::Inline)
    })
    .await
    {
        Some(Ok(raw)) => FontOutcome::Specimen(Arc::new(raw.into())),
        Some(Err(Refusal::Damaged)) => FontOutcome::Damaged,
        Some(Err(Refusal::NeedsHelper)) => FontOutcome::NeedsHelper,
        Some(Err(Refusal::Stopped)) | None => FontOutcome::TooLong,
    }
}

/// `None` when no helper could be started.
#[cfg(not(target_arch = "wasm32"))]
async fn helper_font(launcher: Launcher, bytes: Arc<Vec<u8>>) -> Option<FontOutcome> {
    // Dropping this future drops the worker, which kills the helper.
    let worker = Worker::new(launcher);
    let payload = Payload::new(wire::font_head(true), bytes);
    match worker
        .call(payload, limit(OPEN_LIMIT), wire::MAX_REPLY)
        .await
    {
        Ok(reply) => Some(match wire::read_font_reply(&reply) {
            Some(Ok(raw)) => FontOutcome::Specimen(Arc::new(raw.into())),
            Some(Err(Refusal::Stopped)) => FontOutcome::TooLong,
            Some(Err(Refusal::NeedsHelper)) | Some(Err(Refusal::Damaged)) | None => {
                FontOutcome::Damaged
            }
        }),
        Err(CallError::Unavailable) => None,
        Err(CallError::Deadline | CallError::Busy) => Some(FontOutcome::TooLong),
        Err(CallError::TooLarge | CallError::Failed) => Some(FontOutcome::Damaged),
    }
}

/// An opened database, wherever its connection lives.
pub(super) struct Opened {
    pub tables: Vec<Table>,
    engine: Engine,
}

enum Engine {
    Inline(Box<Database>),
    /// A helper process holding the connection; it is killed when this is dropped.
    #[cfg(not(target_arch = "wasm32"))]
    Helper(Worker),
}

pub(super) async fn open_database(helper: Helper, bytes: Arc<Vec<u8>>) -> Result<Opened, String> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(launcher) = helper.launcher.clone()
        && let Some(opened) = helper_database(launcher, bytes.clone()).await
    {
        return opened;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = helper;
    if bytes.len() > INLINE_DATABASE_BYTES {
        return Err(DATABASE_NEEDS_HELPER.to_owned());
    }
    guarded(limit(OPEN_LIMIT), move |stop| Database::open(&bytes, &stop))
        .await
        .map_or_else(
            || Err(TOO_LONG.to_owned()),
            |opened| {
                opened
                    .map(|database| Opened {
                        tables: database.tables.clone(),
                        engine: Engine::Inline(Box::new(database)),
                    })
                    .map_err(|error| error.to_string())
            },
        )
}

#[cfg(not(target_arch = "wasm32"))]
async fn helper_database(
    launcher: Launcher,
    bytes: Arc<Vec<u8>>,
) -> Option<Result<Opened, String>> {
    let worker = Worker::new(launcher);
    let payload = Payload::new(wire::open_head(), bytes);
    match worker
        .call(payload.clone(), limit(OPEN_LIMIT), wire::MAX_REPLY)
        .await
    {
        Ok(reply) => Some(match wire::read_open_reply(&reply) {
            Some(Ok(tables)) => {
                // A helper that is killed later is replaced by one that opens this file again,
                // in the time an open has and not in the time of the page that needs it.
                worker.set_prelude(Some((payload, limit(OPEN_LIMIT))));
                Ok(Opened {
                    tables,
                    engine: Engine::Helper(worker),
                })
            }
            Some(Err(error)) => Err(error.to_string()),
            None => Err(UNREADABLE.to_owned()),
        }),
        Err(CallError::Unavailable) => None,
        Err(CallError::Deadline | CallError::Busy) => Some(Err(TOO_LONG.to_owned())),
        Err(CallError::TooLarge | CallError::Failed) => Some(Err(UNREADABLE.to_owned())),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
impl Opened {
    pub(super) fn helper(&self) -> Option<&Worker> {
        match &self.engine {
            Engine::Helper(worker) => Some(worker),
            Engine::Inline(_) => None,
        }
    }
}

impl Opened {
    /// One page of a table. A helper that takes longer than [`PAGE_LIMIT`] is killed and the next
    /// request starts another.
    pub(super) async fn page(self: Arc<Self>, table: usize, page: usize) -> Result<Page, String> {
        match &self.engine {
            #[cfg(not(target_arch = "wasm32"))]
            Engine::Helper(worker) => {
                let payload = Payload::from(wire::page_head(table, page));
                match worker
                    .call(payload, limit(PAGE_LIMIT), wire::MAX_REPLY)
                    .await
                {
                    Ok(reply) => match wire::read_page_reply(&reply) {
                        Some(page) => page.map_err(|error| error.to_string()),
                        None => Err(UNREADABLE.to_owned()),
                    },
                    Err(CallError::Deadline | CallError::Busy) => Err(TOO_LONG.to_owned()),
                    Err(_) => Err(DatabaseError::TableUnavailable.to_string()),
                }
            }
            Engine::Inline(_) => {
                let shared = self.clone();
                guarded(limit(PAGE_LIMIT), move |stop| match &shared.engine {
                    Engine::Inline(database) => database.page(table, page, &stop),
                    #[cfg(not(target_arch = "wasm32"))]
                    Engine::Helper(_) => Err(DatabaseError::TableUnavailable),
                })
                .await
                .map_or_else(
                    || Err(TOO_LONG.to_owned()),
                    |page| page.map_err(|error| error.to_string()),
                )
            }
        }
    }
}

/// An opened office document, wherever it lives.
pub(super) struct OfficeSession {
    pub outline: Outline,
    engine: OfficeEngine,
}

enum OfficeEngine {
    Inline(Box<Document>),
    /// A helper process holding the document; it is killed when this is dropped.
    #[cfg(not(target_arch = "wasm32"))]
    Helper(Worker),
}

pub(super) async fn open_office(
    helper: Helper,
    kind: OfficeKind,
    bytes: Arc<Vec<u8>>,
) -> Result<OfficeSession, String> {
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(launcher) = helper.launcher.clone()
        && let Some(opened) = helper_office(launcher, kind, bytes.clone()).await
    {
        return opened;
    }
    #[cfg(target_arch = "wasm32")]
    let _ = helper;
    let opened = guarded(limit(OPEN_LIMIT), move |stop| {
        Document::open(kind, &bytes, Limits::INLINE, &stop)
    })
    .await
    .unwrap_or(Err(OfficeError::Stopped));
    match opened {
        Ok(document) => Ok(OfficeSession {
            outline: document.outline.clone(),
            engine: OfficeEngine::Inline(Box::new(document)),
        }),
        // The helper's larger budget might have read it.
        Err(error) if error.is_budget() => Err(DOCUMENT_NEEDS_HELPER.to_owned()),
        Err(error) => Err(error.to_string()),
    }
}

/// `None` when no helper could be started.
#[cfg(not(target_arch = "wasm32"))]
async fn helper_office(
    launcher: Launcher,
    kind: OfficeKind,
    bytes: Arc<Vec<u8>>,
) -> Option<Result<OfficeSession, String>> {
    let worker = Worker::new(launcher);
    let payload = Payload::new(wire::office_head(kind), bytes);
    let unreadable = || Some(Err(OfficeError::Damaged.to_string()));
    match worker
        .call(payload.clone(), limit(OPEN_LIMIT), wire::MAX_REPLY)
        .await
    {
        Ok(reply) => match wire::read_outline_reply(&reply) {
            Some(Ok(outline)) => {
                worker.set_prelude(Some((payload, limit(OPEN_LIMIT))));
                Some(Ok(OfficeSession {
                    outline,
                    engine: OfficeEngine::Helper(worker),
                }))
            }
            Some(Err(error)) => Some(Err(error.to_string())),
            None => unreadable(),
        },
        Err(CallError::Unavailable) => None,
        Err(CallError::Deadline | CallError::Busy) => Some(Err(DOCUMENT_TOO_LONG.to_owned())),
        Err(CallError::TooLarge | CallError::Failed) => unreadable(),
    }
}

impl OfficeSession {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn helper(&self) -> Option<&Worker> {
        match &self.engine {
            OfficeEngine::Helper(worker) => Some(worker),
            OfficeEngine::Inline(_) => None,
        }
    }

    /// One page of a section.
    pub(super) async fn part(
        self: Arc<Self>,
        section: usize,
        page: u32,
        column_page: u32,
    ) -> Result<Part, String> {
        let unreadable = || OfficeError::Damaged.to_string();
        match &self.engine {
            #[cfg(not(target_arch = "wasm32"))]
            OfficeEngine::Helper(worker) => {
                let payload = Payload::from(wire::part_head(section, page, column_page));
                match worker
                    .call(payload, limit(PAGE_LIMIT), wire::MAX_REPLY)
                    .await
                {
                    Ok(reply) => wire::read_part_reply(&reply).ok_or_else(unreadable),
                    Err(CallError::Deadline | CallError::Busy) => Err(DOCUMENT_TOO_LONG.to_owned()),
                    Err(_) => Err(unreadable()),
                }
            }
            // A page is a bounded copy out of the parsed document.
            OfficeEngine::Inline(document) => document
                .part(section, page, column_page)
                .ok_or_else(unreadable),
        }
    }
}

/// An opened PDF: the pages are drawn by the helper process that holds it.
pub(super) struct PdfSession {
    pub pages: usize,
    #[cfg(not(target_arch = "wasm32"))]
    worker: Worker,
    #[cfg(not(target_arch = "wasm32"))]
    page_limit: Duration,
}

#[cfg(not(target_arch = "wasm32"))]
pub(super) async fn open_pdf(helper: Helper, bytes: Arc<Vec<u8>>) -> Result<PdfSession, String> {
    let refused = || PDF_NEEDS_HELPER.to_owned();
    let worker = Worker::new(helper.pdf_launcher().ok_or_else(refused)?);
    let payload = Payload::new(wire::pdf_head(), bytes);
    match worker
        .call(payload.clone(), helper.pdf_open_limit, wire::MAX_REPLY)
        .await
    {
        Ok(reply) => match wire::read_pdf_reply(&reply) {
            Some(Ok(pages)) => {
                // A replacement helper opens the file again in the usual time.
                worker.set_prelude(Some((payload, limit(OPEN_LIMIT))));
                Ok(PdfSession {
                    pages,
                    worker,
                    page_limit: helper.pdf_page_limit,
                })
            }
            Some(Err(error)) => Err(error.to_string()),
            None => Err(PdfError::Damaged.to_string()),
        },
        Err(CallError::Unavailable) => Err(refused()),
        Err(CallError::Deadline) => Err(PDF_TOO_LONG.to_owned()),
        Err(CallError::Busy) => Err(PDF_BUSY.to_owned()),
        Err(CallError::TooLarge | CallError::Failed) => Err(PdfError::Damaged.to_string()),
    }
}

#[cfg(target_arch = "wasm32")]
pub(super) async fn open_pdf(_: Helper, _: Arc<Vec<u8>>) -> Result<PdfSession, String> {
    Err(PDF_NEEDS_HELPER.to_owned())
}

impl PdfSession {
    #[cfg(all(test, target_os = "linux"))]
    pub(super) fn helper(&self) -> &Worker {
        &self.worker
    }

    /// One page's text for find (`pdf::Document::text`), which the helper reads from the page.
    pub(super) async fn text(&self, page: usize) -> Result<PageWords, String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let failed = || PDF_FIND_FAILED.to_owned();
            let payload = Payload::from(wire::pdf_text_head(page));
            match self
                .worker
                .call(payload, self.page_limit, wire::MAX_REPLY)
                .await
            {
                Ok(reply) => match wire::read_pdf_text_reply(&reply) {
                    Some(Ok(words)) => Ok(words),
                    Some(Err(_)) | None => Err(failed()),
                },
                Err(CallError::Busy) => Err(PDF_BUSY.to_owned()),
                Err(_) => Err(failed()),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = page;
            Err(PDF_NEEDS_HELPER.to_owned())
        }
    }

    /// One page's size and PNG bytes, which the caller checks before they reach a decoder.
    pub(super) async fn page(&self, page: usize) -> Result<PageImage, String> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let failed = || PdfError::Page.to_string();
            let payload = Payload::from(wire::pdf_page_head(page));
            match self
                .worker
                .call(payload, self.page_limit, wire::MAX_REPLY)
                .await
            {
                Ok(reply) => match wire::read_pdf_page_reply(&reply) {
                    Some(image) => image.map_err(|error| error.to_string()),
                    None => Err(failed()),
                },
                Err(CallError::Busy) => Err(PDF_BUSY.to_owned()),
                // A page that runs out of time or memory costs the helper; the next request
                // starts another and the rest of the document still reads.
                Err(_) => Err(failed()),
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = page;
            Err(PDF_NEEDS_HELPER.to_owned())
        }
    }
}
