//! Bounded readers for Office Open XML: Word text and tables, workbook cell values and slide
//! outlines. Port of what apps/web/src/components/files/officeArchive.ts bounds; the web hands
//! the bounded package to a layout engine, and this client shows the content instead.
//!
//! A desktop host runs this in the preview's helper process under [`Limits::HELPER`]. Elsewhere
//! it runs in the app's own process under [`Limits::INLINE`]: nothing here recurses, every part
//! is inflated under a byte cap, the compressed bytes read are budgeted however often a part is
//! named, XML entities are never expanded and each loop polls the [`Stop`], so the work is
//! bounded by those limits alone.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    io::{Cursor, Read},
};

use quick_xml::{
    Reader, XmlVersion,
    events::{BytesStart, Event},
};
use zip::ZipArchive;

use super::{
    archive::{ArchiveError, check_zip_directory},
    stop::Stop,
};

/// TS: `OFFICE_PREVIEW_MAX_BYTES`.
pub(super) const MAX_BYTES: usize = 50 * 1024 * 1024;
/// TS: `OFFICE_PREVIEW_MAX_ROWS` and `OFFICE_PREVIEW_MAX_COLUMNS`.
pub(super) const MAX_ROWS: u32 = 250_000;
pub(super) const MAX_COLUMNS: u32 = 1024;
/// Rows and columns of one workbook page.
pub(super) const ROW_PAGE: u32 = 100;
pub(super) const COLUMN_PAGE: u32 = 50;
const MAX_GRID: u64 = 8_000_000;
pub(super) const MAX_SHEETS: usize = 100;
pub(super) const MAX_SLIDES: usize = 500;
/// Paragraphs and table pieces of one slide.
const MAX_SLIDE_BLOCKS: usize = 500;
/// TS caps XML nesting at 64.
const MAX_DEPTH: usize = 64;
const MAX_ATTRIBUTES: usize = 256;
pub(super) const MAX_CELL_BYTES: usize = 4096;
/// TS: the workbook's cell text budget.
pub(super) const MAX_CELL_TEXT: usize = 1024 * 1024;
const MAX_SHARED_STRINGS: usize = 1_000_000;
const MAX_SHARED_TEXT: usize = 8 * 1024 * 1024;
const MAX_BLOCKS: usize = 50_000;
pub(super) const MAX_PARAGRAPH_BYTES: usize = 128 * 1024;
const MAX_DOCUMENT_TEXT: usize = 4 * 1024 * 1024;
pub(super) const MAX_TABLE_COLUMNS: usize = 64;
pub(super) const MAX_TABLE_CELL_BYTES: usize = 1024;
pub(super) const TABLE_ROWS_PER_BLOCK: usize = 50;
pub(super) const MAX_TITLE_BYTES: usize = 200;
/// A page of blocks closes at this weight (a line or a table row is one) or this much text.
pub(super) const PAGE_WEIGHT: usize = 60;
pub(super) const PAGE_TEXT: usize = 32 * 1024;
/// TS: `total > max(bytes * 200, 8 MiB)`.
const MAX_RATIO: usize = 200;
const RATIO_FLOOR: usize = 8 * 1024 * 1024;
/// Compressed bytes of every part read together, as `max(bytes * 2, 1 MiB)`. Parts that are each
/// read once fit in the file's own length.
const READ_RATIO: usize = 2;
const READ_FLOOR: usize = 1024 * 1024;

/// What one open may read and produce.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    pub file_bytes: usize,
    /// Inflated bytes of every part read together.
    expanded_bytes: usize,
    /// TS: spreadsheets may expand further than documents.
    sheet_expanded_bytes: usize,
    sheet_part_bytes: usize,
    part_bytes: usize,
    /// TS keeps the first 4 MiB of `word/document.xml`.
    word_body_bytes: usize,
    events: usize,
    cells: usize,
}

impl Limits {
    /// The helper's budget.
    #[cfg(any(test, not(target_arch = "wasm32")))]
    pub(super) const HELPER: Self = Self {
        file_bytes: MAX_BYTES,
        expanded_bytes: MAX_BYTES,
        sheet_expanded_bytes: 128 * 1024 * 1024,
        sheet_part_bytes: 64 * 1024 * 1024,
        part_bytes: 8 * 1024 * 1024,
        word_body_bytes: 4 * 1024 * 1024,
        events: 20_000_000,
        cells: 2_000_000,
    };
    pub(super) const INLINE: Self = Self {
        file_bytes: 2 * 1024 * 1024,
        expanded_bytes: 8 * 1024 * 1024,
        sheet_expanded_bytes: 8 * 1024 * 1024,
        sheet_part_bytes: 4 * 1024 * 1024,
        part_bytes: 2 * 1024 * 1024,
        word_body_bytes: 1024 * 1024,
        events: 400_000,
        cells: 50_000,
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::screens::panel) enum OfficeKind {
    Word = 1,
    Workbook = 2,
    Presentation = 3,
}

impl OfficeKind {
    /// The kinds with a viewer, from `office_preview_kind`'s name.
    pub(in crate::screens::panel) fn of(kind: &str) -> Option<Self> {
        match kind {
            "docx" => Some(Self::Word),
            "xlsx" => Some(Self::Workbook),
            "pptx" => Some(Self::Presentation),
            _ => None,
        }
    }

    /// The helper protocol's reading of a kind or refusal; wasm has no helper.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn from_code(code: u8) -> Option<Self> {
        [Self::Word, Self::Workbook, Self::Presentation]
            .into_iter()
            .find(|kind| *kind as u8 == code)
    }
}

#[derive(Clone, Copy, Debug, thiserror::Error, PartialEq, Eq)]
pub(super) enum OfficeError {
    #[error("This file is damaged, encrypted, or not a valid Office document.")]
    Damaged = 1,
    #[error("This is not a valid Office Open XML file. Encrypted files are not supported.")]
    NotOffice = 2,
    #[error("This file contains too many archive entries to preview.")]
    TooManyEntries = 3,
    #[error("The expanded document is too large to preview safely.")]
    Expanded = 4,
    #[error("This document contains unsupported XML declarations.")]
    Declarations = 5,
    #[error("This document contains invalid or unsupported XML.")]
    Xml = 6,
    #[error("This document is nested too deeply to preview.")]
    Nesting = 7,
    #[error("This document has too much content to preview.")]
    TooMuch = 8,
    #[error("This workbook contains invalid cell coordinates.")]
    Coordinates = 9,
    #[error("This workbook has invalid or too many sheets.")]
    Sheets = 10,
    #[error("This workbook exceeds the preview limit: 250,000 rows.")]
    RowLimit = 11,
    #[error(
        "This workbook exceeds the preview limit: 2 million cells or 8 million grid positions."
    )]
    CellLimit = 12,
    #[error("This document took too long to preview. Open it in another app.")]
    Stopped = 13,
    #[error("Preview limited to files under 50 MB.")]
    TooLarge = 14,
    #[error("This presentation has no slides to preview.")]
    NoSlides = 15,
}

impl OfficeError {
    /// The helper protocol's reading of a kind or refusal; wasm has no helper.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn from_code(code: u8) -> Option<Self> {
        [
            Self::Damaged,
            Self::NotOffice,
            Self::TooManyEntries,
            Self::Expanded,
            Self::Declarations,
            Self::Xml,
            Self::Nesting,
            Self::TooMuch,
            Self::Coordinates,
            Self::Sheets,
            Self::RowLimit,
            Self::CellLimit,
            Self::Stopped,
            Self::TooLarge,
            Self::NoSlides,
        ]
        .into_iter()
        .find(|error| *error as u8 == code)
    }

    /// Whether a larger budget (the helper's) could have read the file.
    pub(super) fn is_budget(self) -> bool {
        matches!(
            self,
            Self::Expanded | Self::TooMuch | Self::CellLimit | Self::TooLarge
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Block {
    Heading { level: u8, text: String },
    Paragraph(String),
    Item { level: u8, text: String },
    Table(Vec<Vec<String>>),
}

impl Block {
    pub(super) fn weight(&self) -> usize {
        match self {
            Self::Table(rows) => rows.len().max(1),
            Self::Heading { text, .. } | Self::Paragraph(text) | Self::Item { text, .. } => {
                1 + text.len() / 100
            }
        }
    }

    pub(super) fn text_bytes(&self) -> usize {
        match self {
            Self::Table(rows) => rows.iter().flatten().map(String::len).sum(),
            Self::Heading { text, .. } | Self::Paragraph(text) | Self::Item { text, .. } => {
                text.len()
            }
        }
    }
}

/// A document, a slide or a sheet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Section {
    /// A sheet's name or a slide's title.
    pub title: String,
    pub rows: u32,
    pub columns: u32,
    pub pages: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Outline {
    pub kind: OfficeKind,
    /// Something past a limit was left out.
    pub truncated: bool,
    pub sections: Vec<Section>,
}

/// One bounded page of a section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Part {
    Blocks(Vec<Block>),
    Grid {
        first_row: u32,
        first_column: u32,
        rows: Vec<Vec<String>>,
    },
}

enum Content {
    /// Word text, or one entry per slide: its pages of blocks.
    Blocks(Vec<Vec<Vec<Block>>>),
    Sheets(Vec<Cells>),
}

/// A sheet's values: only the cells that hold something.
#[derive(Default)]
struct Cells(BTreeMap<u32, Vec<(u32, String)>>);

/// A parsed document, held to answer page requests.
pub(super) struct Document {
    pub outline: Outline,
    content: Content,
}

impl Document {
    pub(super) fn open(
        kind: OfficeKind,
        bytes: &[u8],
        limits: Limits,
        stop: &Stop,
    ) -> Result<Self, OfficeError> {
        if bytes.len() > limits.file_bytes {
            return Err(OfficeError::TooLarge);
        }
        let mut package = Package::open(kind, bytes, limits, stop)?;
        match kind {
            OfficeKind::Word => word(&mut package),
            OfficeKind::Workbook => workbook(&mut package),
            OfficeKind::Presentation => presentation(&mut package),
        }
    }

    /// `None` for a page the outline does not name.
    pub(super) fn part(&self, section: usize, page: u32, column_page: u32) -> Option<Part> {
        let info = self.outline.sections.get(section)?;
        if page >= info.pages {
            return None;
        }
        match &self.content {
            Content::Blocks(sections) => sections
                .get(section)?
                .get(page as usize)
                .cloned()
                .map(Part::Blocks),
            Content::Sheets(sheets) => {
                let cells = sheets.get(section)?;
                if column_page > 0 && column_page >= info.columns.div_ceil(COLUMN_PAGE) {
                    return None;
                }
                let first_row = page * ROW_PAGE;
                let first_column = column_page * COLUMN_PAGE;
                let height = info.rows.saturating_sub(first_row).min(ROW_PAGE);
                let width = info.columns.saturating_sub(first_column).min(COLUMN_PAGE);
                let rows = (first_row..first_row + height)
                    .map(|row| {
                        let mut values = vec![String::new(); width as usize];
                        for (column, value) in cells.0.get(&row).into_iter().flatten() {
                            if let Some(slot) = column
                                .checked_sub(first_column)
                                .and_then(|at| values.get_mut(at as usize))
                            {
                                value.clone_into(slot);
                            }
                        }
                        values
                    })
                    .collect();
                Some(Part::Grid {
                    first_row,
                    first_column,
                    rows,
                })
            }
        }
    }
}

/// The package: parts are inflated one at a time, each under its cap, with one budget for what
/// all of them inflate to and one for the compressed bytes read to get there.
struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    limits: Limits,
    expanded: usize,
    expanded_max: usize,
    read: usize,
    read_max: usize,
    events: usize,
    stop: &'a Stop,
}

impl<'a> Package<'a> {
    fn open(
        kind: OfficeKind,
        bytes: &'a [u8],
        limits: Limits,
        stop: &'a Stop,
    ) -> Result<Self, OfficeError> {
        // Reject an oversized directory before the ZIP reader allocates for its entries.
        check_zip_directory(bytes).map_err(|error| match error {
            ArchiveError::EntryLimit => OfficeError::TooManyEntries,
            _ => OfficeError::Damaged,
        })?;
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(|_| OfficeError::Damaged)?;
        let total = if kind == OfficeKind::Workbook {
            limits.sheet_expanded_bytes
        } else {
            limits.expanded_bytes
        };
        Ok(Self {
            zip,
            limits,
            expanded: 0,
            expanded_max: total.min(bytes.len().saturating_mul(MAX_RATIO).max(RATIO_FLOOR)),
            read: 0,
            read_max: bytes.len().saturating_mul(READ_RATIO).max(READ_FLOOR),
            events: 0,
            stop,
        })
    }

    /// Inflates at most `cap` bytes of a part. The flag says more was left. `None` for a part
    /// the package does not hold.
    fn inflate(&mut self, name: &str, cap: usize) -> Result<Option<(Vec<u8>, bool)>, OfficeError> {
        let file = match self.zip.by_name(name) {
            Ok(file) => file,
            Err(zip::result::ZipError::FileNotFound) => return Ok(None),
            Err(_) => return Err(OfficeError::Damaged),
        };
        // Inflating costs by what goes in, not by what comes out: a stream padded with empty
        // blocks yields next to nothing. Each read is charged, so that a package whose slides or
        // sheets name one such part over and over stops early.
        let compressed = usize::try_from(file.compressed_size()).unwrap_or(usize::MAX);
        self.read = self.read.saturating_add(compressed);
        if self.read > self.read_max {
            return Err(OfficeError::TooMuch);
        }
        let room = self.expanded_max - self.expanded;
        let limit = cap.min(room);
        let mut source = file.take(limit as u64 + 1);
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 64 * 1024];
        loop {
            if self.stop.is_set() {
                return Err(OfficeError::Stopped);
            }
            let read = source.read(&mut chunk).map_err(|_| OfficeError::Damaged)?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        let more = bytes.len() > limit;
        bytes.truncate(limit);
        self.expanded += bytes.len();
        if more && room <= cap {
            return Err(OfficeError::Expanded);
        }
        Ok(Some((bytes, more)))
    }

    /// A whole XML part as text. A part past its cap refuses the document.
    fn part(&mut self, name: &str, cap: usize) -> Result<Option<String>, OfficeError> {
        match self.inflate(name, cap)? {
            Some((_, true)) => Err(OfficeError::Expanded),
            Some((bytes, false)) => decode(bytes, false).map(Some),
            None => Ok(None),
        }
    }

    fn required(&mut self, name: &str, cap: usize) -> Result<String, OfficeError> {
        self.part(name, cap)?.ok_or(OfficeError::NotOffice)
    }

    fn count_event(&mut self) -> Result<(), OfficeError> {
        self.events += 1;
        if self.events > self.limits.events {
            return Err(OfficeError::TooMuch);
        }
        if self.events.is_multiple_of(1024) && self.stop.is_set() {
            return Err(OfficeError::Stopped);
        }
        Ok(())
    }

    /// Relationship ids of a part's `.rels`, with targets resolved against `base`.
    fn relationships(
        &mut self,
        name: &str,
        base: &str,
    ) -> Result<HashMap<String, (String, String)>, OfficeError> {
        let mut found = HashMap::new();
        let Some(xml) = self.part(name, self.limits.part_bytes)? else {
            return Ok(found);
        };
        let mut reader = Xml::new(&xml);
        while let Some(node) = reader.next(self)? {
            let Node::Open(element) = node else {
                continue;
            };
            if element.name() != "Relationship"
                || element.value("TargetMode")?.as_deref() == Some("External")
            {
                continue;
            }
            if let (Some(id), Some(target)) = (element.value("Id")?, element.value("Target")?)
                && let Some(path) = resolve(base, &target)
                && found.len() < 4096
            {
                let kind = element.value("Type")?.unwrap_or_default().into_owned();
                found.insert(id.into_owned(), (kind, path));
            }
        }
        Ok(found)
    }
}

/// The package path a relationship target names; `None` for one that leaves the package.
fn resolve(base: &str, target: &str) -> Option<String> {
    let (mut parts, target) = match target.strip_prefix('/') {
        Some(absolute) => (Vec::new(), absolute),
        None => (
            base.split('/').filter(|part| !part.is_empty()).collect(),
            target,
        ),
    };
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

/// XML parts are UTF-8 or, marked by their first bytes, UTF-16. `cut` allows a truncated part to
/// end inside a character.
fn decode(bytes: Vec<u8>, cut: bool) -> Result<String, OfficeError> {
    let utf16 = match bytes.get(..2) {
        Some([0xff, 0xfe]) => Some((2, u16::from_le_bytes as fn([u8; 2]) -> u16)),
        Some([0xfe, 0xff]) => Some((2, u16::from_be_bytes as fn([u8; 2]) -> u16)),
        Some([b'<', 0]) => Some((0, u16::from_le_bytes as fn([u8; 2]) -> u16)),
        Some([0, b'<']) => Some((0, u16::from_be_bytes as fn([u8; 2]) -> u16)),
        _ => None,
    };
    if let Some((skip, unit)) = utf16 {
        let units = bytes[skip..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| unit(*pair));
        return Ok(char::decode_utf16(units)
            .map(|ch| ch.unwrap_or('\u{fffd}'))
            .collect());
    }
    let mut text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if cut && error.utf8_error().error_len().is_none() => {
            let valid = error.utf8_error().valid_up_to();
            let mut bytes = error.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).map_err(|_| OfficeError::Xml)?
        }
        Err(_) => return Err(OfficeError::Xml),
    };
    if text.starts_with('\u{feff}') {
        text.drain(..'\u{feff}'.len_utf8());
    }
    Ok(text)
}

struct Element<'a>(BytesStart<'a>);

impl Element<'_> {
    /// The local name: namespace prefixes vary between writers.
    fn name(&self) -> &str {
        self.0.local_name().into_inner()
    }

    /// The first attribute `matches` accepts. Duplicate checks are off: they cost the square of
    /// the attribute count, which is capped here instead.
    fn find(
        &self,
        matches: impl Fn(&str, bool) -> bool,
    ) -> Result<Option<Cow<'_, str>>, OfficeError> {
        let mut attributes = self.0.attributes();
        attributes.with_checks(false);
        for (index, attribute) in attributes.enumerate() {
            if index >= MAX_ATTRIBUTES {
                return Err(OfficeError::TooMuch);
            }
            let attribute = attribute.map_err(|_| OfficeError::Xml)?;
            let key = attribute.key.into_inner();
            let local = attribute.key.local_name().into_inner();
            if matches(local, local.len() != key.len()) {
                // Only the predefined entities and character references resolve.
                return attribute
                    .normalized_value(XmlVersion::Implicit1_0)
                    .map(Some)
                    .map_err(|_| OfficeError::Xml);
            }
        }
        Ok(None)
    }

    fn value(&self, name: &str) -> Result<Option<Cow<'_, str>>, OfficeError> {
        self.find(|local, _| local == name)
    }

    /// The `r:id` of a slide or sheet entry, which also has a plain `id` or `sheetId`.
    fn relationship_id(&self) -> Result<Option<Cow<'_, str>>, OfficeError> {
        self.find(|local, prefixed| local == "id" && prefixed)
    }

    fn number<T: std::str::FromStr>(&self, name: &str) -> Result<Option<T>, OfficeError> {
        Ok(self.value(name)?.and_then(|value| value.parse().ok()))
    }
}

enum Node<'a> {
    Open(Element<'a>),
    Close(String),
    Text(Cow<'a, str>),
}

/// A pull reader that never expands an entity and counts depth and events.
struct Xml<'a> {
    reader: Reader<&'a [u8]>,
    depth: usize,
}

impl<'a> Xml<'a> {
    fn new(source: &'a str) -> Self {
        let mut reader = Reader::from_str(source);
        // `<a/>` reads as an open and a close, so there is one shape to handle.
        reader.config_mut().expand_empty_elements = true;
        Self { reader, depth: 0 }
    }

    fn next(&mut self, package: &mut Package<'_>) -> Result<Option<Node<'a>>, OfficeError> {
        loop {
            package.count_event()?;
            return match self.reader.read_event().map_err(|_| OfficeError::Xml)? {
                Event::Start(element) => {
                    self.depth += 1;
                    if self.depth > MAX_DEPTH {
                        return Err(OfficeError::Nesting);
                    }
                    Ok(Some(Node::Open(Element(element))))
                }
                Event::End(end) => {
                    self.depth = self.depth.saturating_sub(1);
                    Ok(Some(Node::Close(end.local_name().into_inner().to_owned())))
                }
                Event::Text(text) => Ok(Some(Node::Text(text.xml10_content()))),
                Event::CData(text) => Ok(Some(Node::Text(text.xml10_content()))),
                Event::GeneralRef(reference) => {
                    let ch = match reference.resolve_char_ref().map_err(|_| OfficeError::Xml)? {
                        Some(ch) => ch.to_string(),
                        None => quick_xml::escape::resolve_predefined_entity(&reference)
                            .ok_or(OfficeError::Declarations)?
                            .to_owned(),
                    };
                    Ok(Some(Node::Text(Cow::Owned(ch))))
                }
                // A document type could declare entities; none is ever read.
                Event::DocType(_) => Err(OfficeError::Declarations),
                Event::Eof if self.depth == 0 => Ok(None),
                Event::Eof => Err(OfficeError::Xml),
                _ => continue,
            };
        }
    }
}

/// Appends as much of `text` as fits under `limit` bytes; false when some did not.
fn push_bounded(into: &mut String, text: &str, limit: usize) -> bool {
    let room = limit.saturating_sub(into.len());
    if text.len() <= room {
        into.push_str(text);
        return true;
    }
    into.push_str(&text[..text.floor_char_boundary(room)]);
    false
}

/// Blocks gathered into bounded pages.
#[derive(Default)]
struct Pages {
    pages: Vec<Vec<Block>>,
    weight: usize,
    text: usize,
}

impl Pages {
    fn push(&mut self, block: Block) {
        let weight = block.weight();
        let text = block.text_bytes();
        let full = self.weight + weight > PAGE_WEIGHT || self.text + text > PAGE_TEXT;
        if self.pages.is_empty() || (full && self.weight > 0) {
            self.pages.push(Vec::new());
            self.weight = 0;
            self.text = 0;
        }
        self.weight += weight;
        self.text += text;
        if let Some(page) = self.pages.last_mut() {
            page.push(block);
        }
    }

    fn finish(mut self) -> Vec<Vec<Block>> {
        if self.pages.is_empty() {
            self.pages.push(Vec::new());
        }
        self.pages
    }
}

/// A table being read: Word's `tbl`/`tr`/`tc` and DrawingML's are the same shape. A table nested
/// in a cell reads as that cell's text.
#[derive(Default)]
struct TableReader {
    depth: usize,
    rows: Vec<Vec<String>>,
    row: Vec<String>,
    cell: String,
}

impl TableReader {
    fn open(&mut self, name: &str) {
        match name {
            "tbl" => self.depth += 1,
            "tr" if self.depth == 1 => self.row.clear(),
            "tc" if self.depth == 1 => self.cell.clear(),
            _ => {}
        }
    }

    /// The finished table's blocks, when `name` closed the outermost one.
    fn close(&mut self, name: &str, truncated: &mut bool) -> Option<Vec<Block>> {
        match name {
            "tc" if self.depth == 1 => {
                if self.row.len() < MAX_TABLE_COLUMNS {
                    self.row.push(std::mem::take(&mut self.cell));
                } else {
                    *truncated = true;
                }
            }
            "tr" if self.depth == 1 => {
                if self.rows.len() < MAX_BLOCKS {
                    self.rows.push(std::mem::take(&mut self.row));
                } else {
                    *truncated = true;
                }
            }
            "tbl" if self.depth > 0 => {
                self.depth -= 1;
                if self.depth == 0 {
                    let rows = std::mem::take(&mut self.rows);
                    return Some(
                        rows.chunks(TABLE_ROWS_PER_BLOCK)
                            .map(|rows| Block::Table(rows.to_vec()))
                            .collect(),
                    );
                }
            }
            _ => {}
        }
        None
    }

    fn add_paragraph(&mut self, text: &str, truncated: &mut bool) {
        if !self.cell.is_empty() && !text.is_empty() {
            *truncated |= !push_bounded(&mut self.cell, " ", MAX_TABLE_CELL_BYTES);
        }
        *truncated |= !push_bounded(&mut self.cell, text, MAX_TABLE_CELL_BYTES);
    }
}

#[derive(Default)]
struct Paragraph {
    text: String,
    style: Option<String>,
    list_level: Option<u8>,
    outline_level: Option<u8>,
}

/// Heading levels of the styles that are headings.
fn heading_styles(package: &mut Package<'_>) -> Result<HashMap<String, u8>, OfficeError> {
    let mut levels = HashMap::new();
    let Some(xml) = package.part("word/styles.xml", package.limits.part_bytes)? else {
        return Ok(levels);
    };
    let mut reader = Xml::new(&xml);
    let mut style: Option<String> = None;
    while let Some(node) = reader.next(package)? {
        match node {
            Node::Open(element) => {
                let level = match element.name() {
                    "style" => {
                        style = element.value("styleId")?.map(Cow::into_owned);
                        None
                    }
                    "name" => element.value("val")?.and_then(|name| {
                        let name = name.to_ascii_lowercase();
                        if name == "title" {
                            return Some(1);
                        }
                        name.strip_prefix("heading ")?.parse::<u8>().ok()
                    }),
                    "outlineLvl" => element
                        .number::<u8>("val")?
                        .filter(|level| *level < 9)
                        .map(|level| level + 1),
                    _ => None,
                };
                if let (Some(level), Some(style)) = (level, &style)
                    && levels.len() < 4096
                {
                    levels.insert(style.clone(), level);
                }
            }
            Node::Close(name) if name == "style" => style = None,
            _ => {}
        }
    }
    Ok(levels)
}

fn word(package: &mut Package<'_>) -> Result<Document, OfficeError> {
    let styles = heading_styles(package)?;
    let (bytes, mut truncated) = package
        .inflate("word/document.xml", package.limits.word_body_bytes)?
        .ok_or(OfficeError::NotOffice)?;
    let cut = truncated;
    let xml = decode(bytes, cut)?;
    let mut reader = Xml::new(&xml);
    let mut pages = Pages::default();
    let mut blocks = 0;
    let mut text_total = 0;
    let mut table = TableReader::default();
    // Paragraphs nest through text boxes.
    let mut open = Vec::<Paragraph>::new();
    // The names of the enclosing elements; their number is capped by the reader.
    let mut path = Vec::<String>::new();
    // Depth at which a subtree whose text is not the document's began.
    let mut skipped: Option<usize> = None;
    loop {
        let node = match reader.next(package) {
            Ok(Some(node)) => node,
            Ok(None) => break,
            // A body cut at its byte cap ends inside a tag; what came before stands.
            Err(OfficeError::Xml) if cut => break,
            Err(error) => return Err(error),
        };
        match node {
            Node::Open(element) => {
                let name = element.name();
                let parent = path.last().map(String::as_str);
                if skipped.is_none() {
                    match name {
                        // A text box's fallback copy, field codes, and what tracked changes keep of
                        // the document as it was.
                        "Fallback" | "instrText" | "delText" | "moveFrom" | "pPrChange"
                        | "rPrChange" => skipped = Some(path.len()),
                        "p" => open.push(Paragraph::default()),
                        "t" => {}
                        "tab" if parent == Some("r") => {
                            if let Some(paragraph) = open.last_mut() {
                                push_bounded(&mut paragraph.text, "\t", MAX_PARAGRAPH_BYTES);
                            }
                        }
                        "br" | "cr" if parent == Some("r") => {
                            if let Some(paragraph) = open.last_mut() {
                                push_bounded(&mut paragraph.text, "\n", MAX_PARAGRAPH_BYTES);
                            }
                        }
                        "noBreakHyphen" => {
                            if let Some(paragraph) = open.last_mut() {
                                push_bounded(&mut paragraph.text, "-", MAX_PARAGRAPH_BYTES);
                            }
                        }
                        "pStyle" => {
                            if let Some(paragraph) = open.last_mut() {
                                paragraph.style = element.value("val")?.map(Cow::into_owned);
                            }
                        }
                        "numPr" => {
                            if let Some(paragraph) = open.last_mut() {
                                paragraph.list_level.get_or_insert(0);
                            }
                        }
                        "ilvl" => {
                            if let Some(paragraph) = open.last_mut() {
                                paragraph.list_level =
                                    Some(element.number::<u8>("val")?.unwrap_or(0).min(8));
                            }
                        }
                        "outlineLvl" => {
                            if let Some(paragraph) = open.last_mut() {
                                paragraph.outline_level = element
                                    .number::<u8>("val")?
                                    .filter(|level| *level < 9)
                                    .map(|level| level + 1);
                            }
                        }
                        name => table.open(name),
                    }
                }
                path.push(name.to_owned());
            }
            Node::Text(text) => {
                if skipped.is_none()
                    && path.last().is_some_and(|name| name == "t")
                    && let Some(paragraph) = open.last_mut()
                {
                    truncated |= !push_bounded(&mut paragraph.text, &text, MAX_PARAGRAPH_BYTES);
                }
            }
            Node::Close(name) => {
                path.pop();
                if skipped == Some(path.len()) {
                    skipped = None;
                    continue;
                }
                if skipped.is_some() {
                    continue;
                }
                if name == "p"
                    && let Some(paragraph) = open.pop()
                {
                    text_total += paragraph.text.len();
                    if text_total > MAX_DOCUMENT_TEXT {
                        truncated = true;
                        break;
                    }
                    if table.depth > 0 {
                        table.add_paragraph(&paragraph.text, &mut truncated);
                    } else if !paragraph.text.trim().is_empty() {
                        let heading = paragraph.outline_level.or_else(|| {
                            paragraph
                                .style
                                .as_ref()
                                .and_then(|style| styles.get(style).copied())
                        });
                        blocks += 1;
                        pages.push(match (heading, paragraph.list_level) {
                            (Some(level), _) => Block::Heading {
                                level,
                                text: paragraph.text,
                            },
                            (None, Some(level)) => Block::Item {
                                level,
                                text: paragraph.text,
                            },
                            (None, None) => Block::Paragraph(paragraph.text),
                        });
                    }
                }
                if let Some(finished) = table.close(&name, &mut truncated) {
                    for block in finished {
                        blocks += 1;
                        pages.push(block);
                    }
                }
                if blocks >= MAX_BLOCKS {
                    truncated = true;
                    break;
                }
            }
        }
    }
    let pages = pages.finish();
    Ok(Document {
        outline: Outline {
            kind: OfficeKind::Word,
            truncated,
            sections: vec![Section {
                title: String::new(),
                rows: 0,
                columns: 0,
                pages: pages.len() as u32,
            }],
        },
        content: Content::Blocks(vec![pages]),
    })
}

fn presentation(package: &mut Package<'_>) -> Result<Document, OfficeError> {
    let xml = package.required("ppt/presentation.xml", package.limits.part_bytes)?;
    let relationships = package.relationships("ppt/_rels/presentation.xml.rels", "ppt")?;
    let mut reader = Xml::new(&xml);
    let mut slides = Vec::new();
    let mut truncated = false;
    while let Some(node) = reader.next(package)? {
        if let Node::Open(element) = node
            && element.name() == "sldId"
        {
            let path = element
                .relationship_id()?
                .and_then(|id| relationships.get(id.as_ref()))
                .map(|(_, path)| path.clone())
                .ok_or(OfficeError::Damaged)?;
            if slides.len() == MAX_SLIDES {
                truncated = true;
                break;
            }
            slides.push(path);
        }
    }
    if slides.is_empty() {
        return Err(OfficeError::NoSlides);
    }
    let mut sections = Vec::new();
    let mut content = Vec::new();
    let mut text_total = 0;
    for path in slides {
        if text_total > MAX_DOCUMENT_TEXT {
            truncated = true;
            break;
        }
        let xml = package.required(&path, package.limits.part_bytes)?;
        let (title, blocks) = slide(package, &xml, &mut truncated)?;
        text_total += blocks.iter().map(Block::text_bytes).sum::<usize>() + title.len();
        let mut pages = Pages::default();
        for block in blocks {
            pages.push(block);
        }
        let pages = pages.finish();
        sections.push(Section {
            title,
            rows: 0,
            columns: 0,
            pages: pages.len() as u32,
        });
        content.push(pages);
    }
    Ok(Document {
        outline: Outline {
            kind: OfficeKind::Presentation,
            truncated,
            sections,
        },
        content: Content::Blocks(content),
    })
}

/// A slide's title and the rest of its text and tables, in drawing order.
fn slide(
    package: &mut Package<'_>,
    xml: &str,
    truncated: &mut bool,
) -> Result<(String, Vec<Block>), OfficeError> {
    let mut reader = Xml::new(xml);
    let mut title = String::new();
    let mut blocks = Vec::new();
    let mut table = TableReader::default();
    // The current shape is a title, or another placeholder (whose paragraphs are bullets).
    let mut placeholder: Option<bool> = None;
    let mut paragraph: Option<(u8, String)> = None;
    let mut in_text = false;
    while let Some(node) = reader.next(package)? {
        match node {
            Node::Open(element) => match element.name() {
                "sp" => placeholder = None,
                "ph" => {
                    let kind = element.value("type")?;
                    placeholder = Some(matches!(kind.as_deref(), Some("title" | "ctrTitle")));
                }
                "p" => paragraph = Some((0, String::new())),
                "pPr" => {
                    if let Some((level, _)) = &mut paragraph {
                        *level = element.number::<u8>("lvl")?.unwrap_or(0).min(8);
                    }
                }
                "br" => {
                    if let Some((_, text)) = &mut paragraph {
                        push_bounded(text, "\n", MAX_PARAGRAPH_BYTES);
                    }
                }
                "t" => in_text = true,
                name => table.open(name),
            },
            Node::Text(value) => {
                if in_text && let Some((_, text)) = &mut paragraph {
                    *truncated |= !push_bounded(text, &value, MAX_PARAGRAPH_BYTES);
                }
            }
            Node::Close(name) => {
                match name.as_str() {
                    "t" => in_text = false,
                    "sp" => placeholder = None,
                    "p" => {
                        if let Some((level, text)) = paragraph.take() {
                            if table.depth > 0 {
                                table.add_paragraph(&text, truncated);
                            } else if !text.trim().is_empty() {
                                if placeholder == Some(true) {
                                    if !title.is_empty() {
                                        push_bounded(&mut title, " ", MAX_TITLE_BYTES);
                                    }
                                    push_bounded(&mut title, &text, MAX_TITLE_BYTES);
                                } else if placeholder.is_some() || level > 0 {
                                    blocks.push(Block::Item { level, text });
                                } else {
                                    blocks.push(Block::Paragraph(text));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                if let Some(finished) = table.close(&name, truncated) {
                    blocks.extend(finished);
                }
                if blocks.len() >= MAX_SLIDE_BLOCKS {
                    *truncated = true;
                    break;
                }
            }
        }
    }
    Ok((title, blocks))
}

fn workbook(package: &mut Package<'_>) -> Result<Document, OfficeError> {
    let xml = package.required("xl/workbook.xml", package.limits.part_bytes)?;
    let relationships = package.relationships("xl/_rels/workbook.xml.rels", "xl")?;
    let mut reader = Xml::new(&xml);
    let mut sheets = Vec::new();
    let mut date_1904 = false;
    while let Some(node) = reader.next(package)? {
        let Node::Open(element) = node else {
            continue;
        };
        match element.name() {
            "workbookPr" => {
                date_1904 = matches!(element.value("date1904")?.as_deref(), Some("1" | "true"));
            }
            "sheet" => {
                let (kind, path) = element
                    .relationship_id()?
                    .and_then(|id| relationships.get(id.as_ref()))
                    .ok_or(OfficeError::Sheets)?;
                // Chart sheets and other non-grid sheets hold no cells.
                if !kind.ends_with("/worksheet") {
                    continue;
                }
                if sheets.len() == MAX_SHEETS {
                    return Err(OfficeError::Sheets);
                }
                let mut name = String::new();
                push_bounded(
                    &mut name,
                    &element.value("name")?.unwrap_or_default(),
                    MAX_TITLE_BYTES,
                );
                sheets.push((name, path.clone()));
            }
            _ => {}
        }
    }
    if sheets.is_empty() {
        return Err(OfficeError::Sheets);
    }
    let part_of = |suffix: &str, default: &str| {
        relationships
            .values()
            .find(|(kind, _)| kind.ends_with(suffix))
            .map_or_else(|| default.to_owned(), |(_, path)| path.clone())
    };
    let mut truncated = false;
    let strings = shared_strings(
        package,
        &part_of("/sharedStrings", "xl/sharedStrings.xml"),
        &mut truncated,
    )?;
    let formats = number_formats(package, &part_of("/styles", "xl/styles.xml"))?;
    let mut values = Values {
        strings,
        formats,
        date_1904,
        text_left: MAX_CELL_TEXT,
        cells_left: package.limits.cells,
    };
    let mut sections = Vec::new();
    let mut content = Vec::new();
    for (name, path) in sheets {
        let xml = package.required(&path, package.limits.sheet_part_bytes)?;
        let (cells, rows, columns) = worksheet(package, &xml, &mut values, &mut truncated)?;
        sections.push(Section {
            title: name,
            rows,
            columns,
            pages: rows.div_ceil(ROW_PAGE).max(1),
        });
        content.push(cells);
    }
    Ok(Document {
        outline: Outline {
            kind: OfficeKind::Workbook,
            truncated,
            sections,
        },
        content: Content::Sheets(content),
    })
}

/// The shared string table. Its entries are referenced by index, so one past a budget stays in
/// place as an empty string.
fn shared_strings(
    package: &mut Package<'_>,
    path: &str,
    truncated: &mut bool,
) -> Result<Vec<String>, OfficeError> {
    let Some(xml) = package.part(path, package.limits.sheet_part_bytes)? else {
        return Ok(Vec::new());
    };
    let mut reader = Xml::new(&xml);
    let mut strings = Vec::new();
    let mut kept = 0;
    let mut current = String::new();
    let mut in_text = false;
    // Phonetic runs repeat the text as a reading guide.
    let mut phonetic = 0_usize;
    while let Some(node) = reader.next(package)? {
        match node {
            Node::Open(element) => match element.name() {
                "si" => current.clear(),
                "rPh" => phonetic += 1,
                "t" => in_text = phonetic == 0,
                _ => {}
            },
            Node::Text(text) => {
                if in_text {
                    *truncated |= !push_bounded(&mut current, &text, MAX_CELL_BYTES);
                }
            }
            Node::Close(name) => match name.as_str() {
                "t" => in_text = false,
                "rPh" => phonetic = phonetic.saturating_sub(1),
                "si" => {
                    if strings.len() == MAX_SHARED_STRINGS {
                        return Err(OfficeError::TooMuch);
                    }
                    if kept + current.len() > MAX_SHARED_TEXT {
                        *truncated = true;
                        strings.push(String::new());
                    } else {
                        kept += current.len();
                        strings.push(current.clone());
                    }
                }
                _ => {}
            },
        }
    }
    Ok(strings)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Format {
    Plain,
    Percent,
    Date,
    DateTime,
    Time,
}

/// What a number format shows, as far as the preview follows it.
fn classify(code: &str) -> Format {
    let mut date = false;
    let mut time = false;
    let mut month = false;
    let mut percent = false;
    let mut chars = code.chars();
    while let Some(ch) = chars.next() {
        match ch.to_ascii_lowercase() {
            // Quoted text, escapes and [colour] or [locale] tags are not tokens.
            '"' => {
                chars.by_ref().find(|ch| *ch == '"');
            }
            '[' => {
                chars.by_ref().find(|ch| *ch == ']');
            }
            '\\' | '_' | '*' => {
                chars.next();
            }
            // Later sections format negatives and text.
            ';' => break,
            'y' | 'd' => date = true,
            'h' | 's' => time = true,
            'm' => month = true,
            '%' => percent = true,
            _ => {}
        }
    }
    match (date || (month && !time), time) {
        (true, true) => Format::DateTime,
        (true, false) => Format::Date,
        (false, true) => Format::Time,
        (false, false) if percent => Format::Percent,
        (false, false) => Format::Plain,
    }
}

/// The format of each cell style, in `cellXfs` order.
fn number_formats(package: &mut Package<'_>, path: &str) -> Result<Vec<Format>, OfficeError> {
    let Some(xml) = package.part(path, package.limits.part_bytes)? else {
        return Ok(Vec::new());
    };
    let mut reader = Xml::new(&xml);
    let mut custom = HashMap::new();
    let mut styles = Vec::new();
    let mut in_styles = false;
    while let Some(node) = reader.next(package)? {
        match node {
            Node::Open(element) => match element.name() {
                "numFmt" => {
                    if let (Some(id), Some(code)) = (
                        element.number::<u32>("numFmtId")?,
                        element.value("formatCode")?,
                    ) && custom.len() < 4096
                    {
                        custom.insert(id, classify(&code));
                    }
                }
                "cellXfs" => in_styles = true,
                "xf" if in_styles && styles.len() < 65_536 => {
                    let id = element.number::<u32>("numFmtId")?.unwrap_or(0);
                    styles.push(custom.get(&id).copied().unwrap_or(match id {
                        9 | 10 => Format::Percent,
                        14..=17 | 27..=36 | 50..=58 => Format::Date,
                        18..=21 | 45..=47 => Format::Time,
                        22 => Format::DateTime,
                        _ => Format::Plain,
                    }));
                }
                _ => {}
            },
            Node::Close(name) if name == "cellXfs" => in_styles = false,
            _ => {}
        }
    }
    Ok(styles)
}

/// A date serial as ISO text; `None` outside the years a spreadsheet holds.
fn date_text(serial: f64, format: Format, date_1904: bool) -> Option<String> {
    if !(0.0..2_958_466.0).contains(&serial) {
        return None;
    }
    let seconds = (serial * 86_400.0).round() as i64;
    let (days, clock) = (seconds / 86_400, seconds % 86_400);
    let time = format!("{:02}:{:02}", clock / 3600, clock / 60 % 60);
    if format == Format::Time {
        return Some(format!("{time}:{:02}", clock % 60));
    }
    // The 1900 system counts a 29 February 1900 that never was.
    let epoch = if date_1904 {
        jiff::civil::date(1904, 1, 1)
    } else if days > 60 {
        jiff::civil::date(1899, 12, 30)
    } else {
        jiff::civil::date(1899, 12, 31)
    };
    let date = epoch
        .checked_add(jiff::Span::new().try_days(days).ok()?)
        .ok()?;
    Some(if format == Format::DateTime {
        format!("{date} {time}")
    } else {
        date.to_string()
    })
}

/// A stored number as a spreadsheet shows it: at most 15 significant digits.
fn number_text(raw: &str) -> Cow<'_, str> {
    match raw.parse::<f64>() {
        Ok(value) if raw.len() > 15 && value.is_finite() => format!("{value:.14e}")
            .parse::<f64>()
            .map_or(Cow::Borrowed(raw), |rounded| rounded.to_string().into()),
        _ => Cow::Borrowed(raw),
    }
}

/// What a workbook's cells are read with, and what is left of its budgets.
struct Values {
    strings: Vec<String>,
    formats: Vec<Format>,
    date_1904: bool,
    text_left: usize,
    cells_left: usize,
}

#[derive(Default)]
struct Cell {
    column: u32,
    kind: String,
    style: usize,
    value: String,
    inline: String,
}

impl Values {
    fn shown<'a>(&'a self, cell: &'a Cell) -> Cow<'a, str> {
        match cell.kind.as_str() {
            "s" => cell
                .value
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|index| self.strings.get(index))
                .map_or("", String::as_str)
                .into(),
            "inlineStr" => cell.inline.as_str().into(),
            "b" => match cell.value.trim() {
                "1" => "TRUE".into(),
                "0" => "FALSE".into(),
                other => other.into(),
            },
            "str" | "e" | "d" => cell.value.as_str().into(),
            _ => {
                let format = self
                    .formats
                    .get(cell.style)
                    .copied()
                    .unwrap_or(Format::Plain);
                let number = cell.value.trim().parse::<f64>().ok();
                match (format, number) {
                    (Format::Date | Format::DateTime | Format::Time, Some(serial)) => {
                        date_text(serial, format, self.date_1904)
                            .map_or_else(|| number_text(&cell.value), Cow::Owned)
                    }
                    (Format::Percent, Some(value)) => {
                        format!("{}%", number_text(&(value * 100.0).to_string())).into()
                    }
                    _ => number_text(&cell.value),
                }
            }
        }
    }
}

/// `AB12` as zero-based row and column, within what a workbook can hold.
fn coordinate(reference: &str) -> Option<(u32, u32)> {
    let letters = reference.bytes().take_while(u8::is_ascii_uppercase).count();
    let digits = &reference[letters..];
    if !(1..=3).contains(&letters)
        || !(1..=7).contains(&digits.len())
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || digits.starts_with('0')
    {
        return None;
    }
    let column = reference
        .bytes()
        .take(letters)
        .fold(0, |column, byte| column * 26 + u32::from(byte - b'A') + 1);
    let row = digits.parse::<u32>().ok()?;
    (column <= 16_384 && row <= 1_048_576).then(|| (row - 1, column - 1))
}

/// A worksheet's values and its extent in rows and columns.
fn worksheet(
    package: &mut Package<'_>,
    xml: &str,
    values: &mut Values,
    truncated: &mut bool,
) -> Result<(Cells, u32, u32), OfficeError> {
    let mut reader = Xml::new(xml);
    let mut cells = Cells::default();
    let (mut rows, mut columns) = (0_u32, 0_u32);
    // One-based number of the current row, and the column the next unnamed cell takes.
    let mut row = 0_u32;
    let mut next_column = 0_u32;
    let mut cell: Option<Cell> = None;
    let mut in_value = false;
    let mut in_inline = false;
    let mut phonetic = 0_usize;
    while let Some(node) = reader.next(package)? {
        match node {
            Node::Open(element) => match element.name() {
                "row" => {
                    row = match element.value("r")? {
                        Some(number) => number
                            .parse()
                            .ok()
                            .filter(|row| (1..=1_048_576).contains(row))
                            .ok_or(OfficeError::Coordinates)?,
                        None => row + 1,
                    };
                    if row > MAX_ROWS {
                        return Err(OfficeError::RowLimit);
                    }
                    next_column = 0;
                }
                "c" => {
                    let column = match element.value("r")? {
                        Some(reference) => {
                            let (named, column) =
                                coordinate(&reference).ok_or(OfficeError::Coordinates)?;
                            if named + 1 != row {
                                return Err(OfficeError::Coordinates);
                            }
                            column
                        }
                        None => next_column,
                    };
                    if row == 0 {
                        return Err(OfficeError::Coordinates);
                    }
                    next_column = column + 1;
                    cell = Some(Cell {
                        column,
                        kind: element.value("t")?.unwrap_or_default().into_owned(),
                        style: element.number("s")?.unwrap_or(0),
                        ..Cell::default()
                    });
                }
                "v" => in_value = true,
                "rPh" => phonetic += 1,
                "t" => in_inline = phonetic == 0,
                _ => {}
            },
            Node::Text(text) => {
                if let Some(cell) = &mut cell {
                    if in_value {
                        *truncated |= !push_bounded(&mut cell.value, &text, MAX_CELL_BYTES);
                    } else if in_inline {
                        *truncated |= !push_bounded(&mut cell.inline, &text, MAX_CELL_BYTES);
                    }
                }
            }
            Node::Close(name) => match name.as_str() {
                "v" => in_value = false,
                "t" => in_inline = false,
                "rPh" => phonetic = phonetic.saturating_sub(1),
                "c" => {
                    let Some(cell) = cell.take() else { continue };
                    if cell.column >= MAX_COLUMNS {
                        *truncated = true;
                        continue;
                    }
                    rows = rows.max(row);
                    columns = columns.max(cell.column + 1);
                    values.cells_left = values
                        .cells_left
                        .checked_sub(1)
                        .ok_or(OfficeError::CellLimit)?;
                    if u64::from(rows) * u64::from(columns) > MAX_GRID {
                        return Err(OfficeError::CellLimit);
                    }
                    let shown = values.shown(&cell);
                    if shown.is_empty() {
                        continue;
                    }
                    let mut kept = String::new();
                    if !push_bounded(&mut kept, &shown, values.text_left) {
                        *truncated = true;
                    }
                    values.text_left -= kept.len();
                    if !kept.is_empty() {
                        cells
                            .0
                            .entry(row - 1)
                            .or_default()
                            .push((cell.column, kept));
                    }
                }
                _ => {}
            },
        }
    }
    Ok((cells, rows, columns))
}

#[cfg(test)]
pub(super) mod tests;
