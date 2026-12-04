//! Port of apps/web/src/components/files/largeText.worker.ts and largeTextProtocol.ts, with the
//! fetching half of LargeTextViewer.tsx: a text file past the 1 MB read is fetched through the
//! signed asset route in byte ranges, indexed into line (or record) offsets, and drawn a page of
//! [`PREVIEW_PAGE_ROWS`] at a time.
//!
//! The worker opens one response for `bytes=0-256 MB` and streams it; the host HTTP adapter here
//! answers whole bodies, so the same bytes arrive as consecutive ranges: a first screen of
//! [`FIRST_SCREEN_BYTES`] (the viewer's prefetch), then [`RANGE_CHUNK_BYTES`] at a time. Every
//! range must name the same total and validator as the first, so a file that changes between
//! ranges fails as the worker's interrupted download does.
//!
//! Bounds, as the worker keeps them: at most [`LARGE_TEXT_MAX_BYTES`] retained, at most
//! [`LARGE_TEXT_MAX_ROWS`] offsets held in pages of [`OFFSET_PAGE_ENTRIES`], records of at most
//! 1 MB and [`LARGE_TEXT_MAX_COLUMNS`] columns.
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    future::Future,
    pin::Pin,
    rc::Rc,
    task::{Context, Poll},
};

use futures::{
    FutureExt,
    channel::mpsc,
    future::{LocalBoxFuture, ready},
    stream::LocalBoxStream,
};

use t3_contracts::assets::AssetResource;

use super::{
    ProjectFiles,
    assets::AssetReadError,
    formats::{DelimitedLimits, parse_delimited_preview},
};
use crate::{
    platform::{Credentials, HttpRequest, HttpResponse, Platform, PlatformError},
    services::assets::blocked_asset_url,
    types::EnvironmentId,
};

pub const LARGE_TEXT_MAX_BYTES: u64 = 256 * 1024 * 1024;
pub const LARGE_TEXT_MAX_ROWS: usize = 5_000_000;
pub const LARGE_TEXT_MAX_COLUMNS: usize = 1024;
pub const PREVIEW_PAGE_ROWS: usize = 32;
/// The worker's `Uint32Array(65536)` offset pages.
pub const OFFSET_PAGE_ENTRIES: usize = 65_536;
/// LargeTextViewer.tsx `FIRST_SCREEN_BYTES`: the first range, so the first screen paints early.
pub const FIRST_SCREEN_BYTES: u64 = 16 * 1024;
/// Every later range.
pub const RANGE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// The worker's and viewer's messages, as TypeScript words them.
pub mod messages {
    pub const LOAD_FAILED: &str = "The file could not be loaded. Close it and try again.";
    pub const TOO_LARGE: &str = "Text previews support files up to 256 MB.";
    pub const BINARY: &str = "This file contains binary data.";
    pub const RECORD_TOO_LONG: &str = "A line or record exceeds the 1 MB preview limit.";
    pub const TOO_MANY_ROWS: &str = "Text previews support up to 5 million rows.";
    pub const INCOMPLETE: &str = "The file download was incomplete. Close it and try again.";
    pub const WAIT_FOR_LOAD: &str = "Wait for the file to finish loading before copying.";
    pub const COPY_IN_PROGRESS: &str = "Another copy is in progress.";
    pub const UNAVAILABLE: &str = "The file is unavailable.";
    /// Chromium's `TextDecoder` (`fatal: true`) message, which the worker passes on.
    pub const NOT_UTF8: &str = "The encoded data was not valid for encoding utf-8";
}

/// The worker's `meta` reply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub count: usize,
    pub columns: usize,
    pub complete: bool,
    pub size_bytes: u64,
}

/// The worker's state: the bytes read so far and the offset of every row start.
pub struct LargeTextIndex {
    delimiter: Option<u8>,
    chunks: Vec<(u64, Vec<u8>)>,
    offsets: Vec<Box<[u32]>>,
    entries: usize,
    size: u64,
    complete: bool,
    columns: usize,
    state: u8,
    field_start: bool,
    cr: bool,
    row_columns: usize,
}

impl LargeTextIndex {
    /// `delimiter` is `,` or a tab for a table; anything else reads as plain lines.
    pub fn new(delimiter: Option<char>) -> Self {
        Self {
            delimiter: delimiter
                .filter(|d| matches!(d, ',' | '\t'))
                .map(|d| d as u8),
            chunks: Vec::new(),
            offsets: vec![vec![0; OFFSET_PAGE_ENTRIES].into_boxed_slice()],
            entries: 1,
            size: 0,
            complete: false,
            columns: 1,
            state: 0,
            field_start: true,
            cr: false,
            row_columns: 1,
        }
    }

    fn at(&self, index: usize) -> u64 {
        u64::from(self.offsets[index / OFFSET_PAGE_ENTRIES][index % OFFSET_PAGE_ENTRIES])
    }

    fn set(&mut self, index: usize, value: u64) {
        let page = index / OFFSET_PAGE_ENTRIES;
        if page == self.offsets.len() {
            self.offsets
                .push(vec![0; OFFSET_PAGE_ENTRIES].into_boxed_slice());
        }
        // Values stay under LARGE_TEXT_MAX_BYTES, which fits in 32 bits.
        self.offsets[page][index % OFFSET_PAGE_ENTRIES] = value as u32;
    }

    /// The worker's read loop body for one chunk.
    pub fn push(&mut self, value: Vec<u8>) -> Result<(), &'static str> {
        if self.size + value.len() as u64 > LARGE_TEXT_MAX_BYTES {
            return Err(messages::TOO_LARGE);
        }
        for (i, &byte) in value.iter().enumerate() {
            let pos = self.size + i as u64;
            if (pos == 0 && byte == 0xef)
                || (pos == 1 && byte == 0xbb)
                || (pos == 2 && byte == 0xbf)
            {
                continue;
            }
            if byte == 0 {
                return Err(messages::BINARY);
            }
            if pos - self.at(self.entries - 1) > MAX_RECORD_BYTES {
                return Err(messages::RECORD_TOO_LONG);
            }
            if self.cr {
                self.cr = false;
                if byte == b'\n' {
                    self.set(self.entries - 1, pos + 1);
                    continue;
                }
            }
            if let Some(delimiter) = self.delimiter {
                if self.state == 1 {
                    if byte == b'"' {
                        self.state = 2;
                    }
                    continue;
                }
                if self.state == 2 {
                    if byte == b'"' {
                        self.state = 1;
                        continue;
                    }
                    self.state = 0;
                }
                if byte == b'"' && self.field_start {
                    self.state = 1;
                    self.field_start = false;
                    continue;
                }
                if byte == delimiter {
                    self.row_columns += 1;
                    self.field_start = true;
                    continue;
                }
            }
            if byte == b'\n' || byte == b'\r' {
                if self.entries > LARGE_TEXT_MAX_ROWS {
                    return Err(messages::TOO_MANY_ROWS);
                }
                self.set(self.entries, pos + 1);
                self.entries += 1;
                self.columns = LARGE_TEXT_MAX_COLUMNS.min(self.columns.max(self.row_columns));
                self.row_columns = 1;
                self.field_start = true;
                self.cr = byte == b'\r';
            } else {
                self.field_start = false;
            }
        }
        let start = self.size;
        self.size += value.len() as u64;
        if !value.is_empty() {
            self.chunks.push((start, value));
        }
        Ok(())
    }

    /// The end of the stream: `total` is the size the response declared (0 when unknown).
    pub fn finish(&mut self, total: u64) -> Result<(), &'static str> {
        if total > 0 && self.size != total {
            return Err(messages::INCOMPLETE);
        }
        if self.size > self.at(self.entries - 1) {
            if self.entries > LARGE_TEXT_MAX_ROWS {
                return Err(messages::TOO_MANY_ROWS);
            }
            self.set(self.entries, self.size);
            self.entries += 1;
            self.columns = LARGE_TEXT_MAX_COLUMNS.min(self.columns.max(self.row_columns));
        }
        self.complete = true;
        Ok(())
    }

    /// The worker posts its first `meta` once a row is indexed, and its last when complete.
    pub fn meta(&self) -> Option<Meta> {
        (self.complete || self.entries > 1).then_some(Meta {
            count: self.entries - 1,
            columns: self.columns,
            complete: self.complete,
            size_bytes: self.size,
        })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Offset pages allocated: the index's own bound.
    pub fn offset_pages(&self) -> usize {
        self.offsets.len()
    }

    /// `read(start, end)`: the bytes between two offsets, decoded as `TextDecoder` does (a
    /// leading byte order mark dropped, invalid UTF-8 refused).
    fn read(&self, start: u64, end: u64) -> Result<String, &'static str> {
        let first = self
            .chunks
            .partition_point(|(chunk, _)| *chunk <= start)
            .saturating_sub(1);
        let mut bytes = Vec::with_capacity((end - start) as usize);
        for (chunk, part) in &self.chunks[first..] {
            if *chunk >= end {
                break;
            }
            let from = start.saturating_sub(*chunk) as usize;
            let to = ((end - chunk) as usize).min(part.len());
            if from < to {
                bytes.extend_from_slice(&part[from..to]);
            }
        }
        let text = String::from_utf8(bytes).map_err(|_| messages::NOT_UTF8)?;
        Ok(match text.strip_prefix('\u{feff}') {
            Some(rest) => rest.to_owned(),
            None => text,
        })
    }

    /// The worker's `page(index)`: `None` while none of its rows are indexed.
    pub fn page(&self, index: usize) -> Option<Result<Vec<Vec<String>>, &'static str>> {
        let start = index.checked_mul(PREVIEW_PAGE_ROWS)?;
        let end = (self.entries - 1).min(start.saturating_add(PREVIEW_PAGE_ROWS));
        if start >= end {
            return None;
        }
        Some(self.read(self.at(start), self.at(end)).map(|text| {
            match self.delimiter {
                Some(delimiter) => {
                    parse_delimited_preview(
                        &text,
                        char::from(delimiter),
                        DelimitedLimits {
                            max_rows: PREVIEW_PAGE_ROWS,
                            max_columns: LARGE_TEXT_MAX_COLUMNS,
                            max_cell_length: 1024 * 1024,
                        },
                    )
                    .rows
                }
                None => split_lines(&text),
            }
        }))
    }
}

/// `text.replace(/\r?\n$|\r$/, "").split(/\r\n|\n|\r/)`, one cell per line.
fn split_lines(text: &str) -> Vec<Vec<String>> {
    let text = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .or_else(|| text.strip_suffix('\r'))
        .unwrap_or(text);
    let mut rows = Vec::new();
    let mut rest = text;
    loop {
        match rest.find(['\r', '\n']) {
            None => {
                rows.push(vec![rest.to_owned()]);
                return rows;
            }
            Some(at) => {
                rows.push(vec![rest[..at].to_owned()]);
                let skip = if rest[at..].starts_with("\r\n") { 2 } else { 1 };
                rest = &rest[at + skip..];
            }
        }
    }
}

/// One ranged read of the signed asset: `bytes=<start>-<end>` (inclusive).
pub type RangeFetch =
    Rc<dyn Fn(u64, u64) -> LocalBoxFuture<'static, Result<HttpResponse, AssetReadError>>>;

/// A range fetch that has no asset to read (a host without the route).
pub fn unavailable_ranges() -> RangeFetch {
    Rc::new(|_, _| ready(Err(AssetReadError::Unavailable)).boxed_local())
}

fn header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn digits(value: &str) -> Option<u64> {
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

/// `Content-Range: bytes <start>-<end>/<total>`, exactly.
fn content_range(response: &HttpResponse) -> Option<(u64, u64, u64)> {
    let value = header(response, "content-range")?.strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (digits(start)?, digits(end)?, digits(total)?);
    (start <= end && end < total).then_some((start, end, total))
}

/// What a ranged load has read: the first total and validator every later range must repeat.
#[derive(Default)]
struct Expected {
    total: Option<u64>,
    validator: Option<Option<String>>,
}

/// Reads one range into `index`; returns the next offset, or `None` once the file is complete.
fn take_range(
    index: &mut LargeTextIndex,
    expected: &mut Expected,
    offset: u64,
    end: u64,
    response: HttpResponse,
) -> Result<Option<u64>, &'static str> {
    let validator = header(&response, "etag").map(str::to_owned);
    if offset == 0
        && response.status == 416
        && header(&response, "content-range") == Some("bytes */0")
    {
        index.finish(0)?;
        return Ok(None);
    }
    if offset == 0 && response.status == 200 {
        // A server that ignores ranges answers the whole file.
        let total = header(&response, "content-length")
            .and_then(digits)
            .unwrap_or(response.body.len() as u64);
        if total > LARGE_TEXT_MAX_BYTES {
            return Err(messages::TOO_LARGE);
        }
        index.push(response.body)?;
        index.finish(total)?;
        return Ok(None);
    }
    if response.status != 206 {
        return Err(if offset == 0 {
            messages::LOAD_FAILED
        } else {
            messages::INCOMPLETE
        });
    }
    let Some((start, last, total)) = content_range(&response) else {
        return Err(messages::LOAD_FAILED);
    };
    match expected.total {
        None if total > LARGE_TEXT_MAX_BYTES => return Err(messages::TOO_LARGE),
        None => {
            expected.total = Some(total);
            expected.validator = Some(validator);
        }
        Some(first) => {
            if first != total || expected.validator.as_ref() != Some(&validator) {
                return Err(messages::INCOMPLETE);
            }
        }
    }
    if start != offset || last > end || response.body.len() as u64 != last - start + 1 {
        return Err(messages::INCOMPLETE);
    }
    index.push(response.body)?;
    if last + 1 >= total {
        index.finish(total)?;
        return Ok(None);
    }
    Ok(Some(last + 1))
}

/// A text file being read in ranges: LargeTextViewer's worker, shared by its views.
#[derive(Clone)]
pub struct LargeText(Rc<Shared>);

struct Shared {
    index: RefCell<LargeTextIndex>,
    error: RefCell<Option<String>>,
    listeners: RefCell<Vec<mpsc::UnboundedSender<()>>>,
    copying: Cell<bool>,
}

/// What the viewer draws.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LargeTextView {
    pub meta: Option<Meta>,
    pub error: Option<String>,
}

impl LargeText {
    pub fn new(delimiter: Option<char>) -> Self {
        Self(Rc::new(Shared {
            index: RefCell::new(LargeTextIndex::new(delimiter)),
            error: RefCell::default(),
            listeners: RefCell::default(),
            copying: Cell::new(false),
        }))
    }

    pub fn view(&self) -> LargeTextView {
        LargeTextView {
            meta: self.0.index.borrow().meta(),
            error: self.0.error.borrow().clone(),
        }
    }

    pub fn changes(&self) -> LocalBoxStream<'static, ()> {
        let (sender, receiver) = mpsc::unbounded();
        self.0.listeners.borrow_mut().push(sender);
        Box::pin(receiver)
    }

    fn notify(&self) {
        self.0
            .listeners
            .borrow_mut()
            .retain(|listener| listener.unbounded_send(()).is_ok());
    }

    pub fn page(&self, index: usize) -> Option<Result<Vec<Vec<String>>, String>> {
        self.0
            .index
            .borrow()
            .page(index)
            .map(|page| page.map_err(str::to_owned))
    }

    /// Bytes retained and offset pages held, for tests that check the bounds.
    pub fn retained(&self) -> (u64, usize) {
        let index = self.0.index.borrow();
        (index.size(), index.offset_pages())
    }

    /// The worker's `open`: reads every range through `fetch` until the file is complete or a
    /// range fails. Dropping the future stops the load.
    pub fn load(&self, fetch: RangeFetch) -> LocalBoxFuture<'static, ()> {
        let this = self.clone();
        async move {
            let mut expected = Expected::default();
            let mut offset = 0;
            loop {
                let want = if offset == 0 {
                    FIRST_SCREEN_BYTES
                } else {
                    RANGE_CHUNK_BYTES
                };
                let end = offset + want - 1;
                let result = match fetch(offset, end).await {
                    Err(_) if offset == 0 => Err(messages::LOAD_FAILED),
                    Err(_) => Err(messages::INCOMPLETE),
                    Ok(response) => {
                        let mut index = this.0.index.borrow_mut();
                        take_range(&mut index, &mut expected, offset, end, response)
                    }
                };
                match result {
                    Ok(next) => {
                        this.notify();
                        match next {
                            Some(next) => offset = next,
                            None => return,
                        }
                    }
                    Err(message) => {
                        *this.0.error.borrow_mut() = Some(message.to_owned());
                        this.notify();
                        return;
                    }
                }
            }
        }
        .boxed_local()
    }

    /// The viewer's `copyContents`: the whole file once complete, one copy at a time. Each
    /// chunk is checked as UTF-8 with a yield between chunks, so a 256 MB copy keeps the UI
    /// responsive; a second request meanwhile is refused.
    pub fn copy(&self) -> LocalBoxFuture<'static, Result<String, String>> {
        if self.0.copying.get() {
            return ready(Err(messages::COPY_IN_PROGRESS.to_owned())).boxed_local();
        }
        if !self.0.index.borrow().complete {
            return ready(Err(messages::WAIT_FOR_LOAD.to_owned())).boxed_local();
        }
        self.0.copying.set(true);
        let guard = CopyGuard(self.0.clone());
        async move {
            let count = guard.0.index.borrow().chunks.len();
            let mut bytes = Vec::with_capacity(guard.0.index.borrow().size as usize);
            let mut checked = 0;
            for at in 0..count {
                bytes.extend_from_slice(&guard.0.index.borrow().chunks[at].1);
                // Check what is whole so far; a character split across chunks waits for the next.
                match std::str::from_utf8(&bytes[checked..]) {
                    Ok(_) => checked = bytes.len(),
                    Err(error) if error.error_len().is_none() => {
                        checked += error.valid_up_to();
                    }
                    Err(_) => return Err(messages::NOT_UTF8.to_owned()),
                }
                YieldNow(false).await;
            }
            let text = String::from_utf8(bytes).map_err(|_| messages::NOT_UTF8.to_owned())?;
            drop(guard);
            Ok(match text.strip_prefix('\u{feff}') {
                Some(rest) => rest.to_owned(),
                None => text,
            })
        }
        .boxed_local()
    }

    pub fn copying(&self) -> bool {
        self.0.copying.get()
    }
}

struct CopyGuard(Rc<Shared>);
impl Drop for CopyGuard {
    fn drop(&mut self) {
        self.0.copying.set(false);
    }
}

/// Yields to the executor once.
struct YieldNow(bool);
impl Future for YieldNow {
    type Output = ();
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.0 {
            return Poll::Ready(());
        }
        self.0 = true;
        context.waker().wake_by_ref();
        Poll::Pending
    }
}

impl<P: Platform + Clone + 'static> ProjectFiles<P> {
    /// WorkspaceLargeTextPreview's reads: `resource` is minted once (useAssetUrlState), each range
    /// is a `GET` with `Range` and no credentials, bounded to the bytes it asks for, and the
    /// workspace mutation is in the query so an edited file is read anew.
    pub fn asset_ranges(
        &self,
        environment: &EnvironmentId,
        resource: AssetResource,
        revision: Option<String>,
    ) -> RangeFetch {
        if blocked_asset_url(Some(&resource), &self.read_access(environment)).is_some() {
            return unavailable_ranges();
        }
        let files = self.clone();
        let environment = environment.clone();
        let minted: Rc<RefCell<Option<String>>> = Rc::default();
        Rc::new(move |start, end| {
            let files = files.clone();
            let environment = environment.clone();
            let resource = resource.clone();
            let revision = revision.clone();
            let minted = minted.clone();
            async move {
                let known = minted.borrow().clone();
                let signed = match known {
                    Some(url) => url,
                    None => {
                        let url = files
                            .asset_url(&environment, resource)
                            .await
                            .map_err(|_| AssetReadError::Unavailable)?;
                        *minted.borrow_mut() = Some(url.clone());
                        url
                    }
                };
                let request = range_request(&signed, revision.as_deref(), start, end)?;
                files
                    .platform
                    .http(request)
                    .await
                    .map_err(|error| match error {
                        PlatformError::TooLarge => AssetReadError::TooLarge,
                        _ => AssetReadError::Unavailable,
                    })
            }
            .boxed_local()
        })
    }
}

/// The `GET` for `bytes=<start>-<end>` of a signed URL: no credentials, the workspace mutation
/// in the query, and the host told to refuse more than the range's length.
pub fn range_request(
    signed: &str,
    revision: Option<&str>,
    start: u64,
    end: u64,
) -> Result<HttpRequest, AssetReadError> {
    let mut url = url::Url::parse(signed).map_err(|_| AssetReadError::Unavailable)?;
    if let Some(revision) = revision {
        url.query_pairs_mut()
            .append_pair("workspace-revision", revision);
    }
    let length = end
        .checked_sub(start)
        .and_then(|span| span.checked_add(1))
        .ok_or(AssetReadError::Unavailable)?;
    Ok(HttpRequest {
        method: "GET".into(),
        url: url.into(),
        headers: BTreeMap::from([("range".to_owned(), format!("bytes={start}-{end}"))]),
        body: Vec::new(),
        credentials: Credentials::Omit,
        max_response_bytes: usize::try_from(length).map_err(|_| AssetReadError::TooLarge)?,
    })
}

/// Response headers of a ranged read, for fakes.
pub fn range_response(status: u16, headers: &[(&str, String)], body: Vec<u8>) -> HttpResponse {
    HttpResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect::<BTreeMap<_, _>>(),
        body,
    }
}

/// Answers ranged reads from `bytes` as the asset route does, with validator `etag`.
pub fn serve_range(bytes: &[u8], etag: &str, start: u64, end: u64) -> HttpResponse {
    let size = bytes.len() as u64;
    if size == 0 || start >= size {
        return range_response(
            416,
            &[("content-range", format!("bytes */{size}"))],
            Vec::new(),
        );
    }
    let last = end.min(size - 1);
    range_response(
        206,
        &[
            ("content-range", format!("bytes {start}-{last}/{size}")),
            ("etag", etag.to_owned()),
        ],
        bytes[start as usize..=last as usize].to_vec(),
    )
}

#[cfg(test)]
#[path = "large_text_tests.rs"]
mod tests;
