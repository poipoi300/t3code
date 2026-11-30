//! Where a preview parses an untrusted font or database.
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

use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use super::sqlite::DatabaseError;
use super::{
    font::{FontSpecimen, Mode, Raw, Refusal},
    sqlite::{Database, Page, Table},
    stop::{OPEN_LIMIT, PAGE_LIMIT, guarded, limit},
};
#[cfg(not(target_arch = "wasm32"))]
use super::{
    helper::{PreviewHelper, default_launcher},
    wire,
};
#[cfg(not(target_arch = "wasm32"))]
use t3_platform::isolated::{CallError, Launcher, Payload, Worker};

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
/// Databases the preview parses in its own process are at most this large.
const INLINE_DATABASE_BYTES: usize = 8 * 1024 * 1024;

/// What starts a helper, read where the preview is built (context is not readable later).
#[derive(Clone)]
pub(super) struct Helper {
    #[cfg(not(target_arch = "wasm32"))]
    launcher: Option<Launcher>,
}

impl Helper {
    pub(super) fn current() -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use nsh_core::prelude::use_context;

            Self {
                launcher: use_context::<PreviewHelper>()
                    .map(|PreviewHelper(launcher)| launcher)
                    .or_else(default_launcher),
            }
        }
        #[cfg(target_arch = "wasm32")]
        Self {}
    }

    /// A helper started by `launcher`, as a shell or test provides one.
    #[cfg(all(test, not(target_arch = "wasm32")))]
    pub(super) fn provided(launcher: Launcher) -> Self {
        Self {
            launcher: Some(launcher),
        }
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
        Err(CallError::Deadline) => Some(FontOutcome::TooLong),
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
        Err(CallError::Deadline) => Some(Err(TOO_LONG.to_owned())),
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
                    Err(CallError::Deadline) => Err(TOO_LONG.to_owned()),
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
