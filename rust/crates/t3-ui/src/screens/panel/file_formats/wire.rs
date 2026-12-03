//! The bytes between a preview and the helper process that parses its font or database.
//!
//! Requests are a head (a tag and a few numbers) and a body (the file), replies are one buffer.
//! Every reader is bounds checked and every count is capped, because a reply is as untrusted as
//! the file that produced it: a helper that was fed a hostile file may say anything.

use std::collections::BTreeMap;

use super::{
    font::{Op, Raw, RawGlyph, Refusal},
    office::{self, Block, OfficeError, OfficeKind, Outline, Part, Section},
    pdf_page::{MAX_PAGE_TEXT, MAX_PAGE_TEXT_BYTES, PageImage, PageSize, PageWords, PdfError},
    sqlite::{DatabaseError, Page, Table},
};

pub(super) const FONT: u8 = 1;
pub(super) const OPEN: u8 = 2;
pub(super) const PAGE: u8 = 3;
const OFFICE_OPEN: u8 = 4;
const OFFICE_PART: u8 = 5;
const PDF_OPEN: u8 = 6;
const PDF_PAGE: u8 = 7;
const PDF_TEXT: u8 = 8;
/// Runs a statement and counts its rows. Only the test helper answers it.
#[cfg(test)]
pub(super) const SQL: u8 = 9;

/// The largest reply the host accepts: a font's outlines, one page of cells or blocks, or one
/// drawn PDF page, each bounded below this by what the helper produces.
pub(super) const MAX_REPLY: usize = 16 * 1024 * 1024;
const MAX_GLYPHS: usize = 512;
const MAX_OPS: usize = 4_100;
const MAX_TABLES: usize = 128;
const MAX_COLUMNS: usize = 64;
const MAX_ROWS: usize = 64;
const MAX_PDF_PAGES: usize = 2000;

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, value: u8) -> &mut Self {
        self.0.push(value);
        self
    }

    fn u32(&mut self, value: usize) -> &mut Self {
        self.0
            .extend(u32::try_from(value).unwrap_or(u32::MAX).to_le_bytes());
        self
    }

    fn f32(&mut self, value: f32) -> &mut Self {
        self.0.extend(value.to_le_bytes());
        self
    }

    fn text(&mut self, value: &str) -> &mut Self {
        self.u32(value.len());
        self.0.extend(value.as_bytes());
        self
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.at.checked_add(count)?;
        let slice = self.bytes.get(self.at..end)?;
        self.at = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn u32(&mut self) -> Option<usize> {
        let bytes = self.take(4)?;
        usize::try_from(u32::from_le_bytes(bytes.try_into().ok()?)).ok()
    }

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn text(&mut self) -> Option<String> {
        self.text_within(usize::MAX)
    }

    /// A text of at most `max` bytes.
    fn text_within(&mut self, max: usize) -> Option<String> {
        let length = self.u32().filter(|length| *length <= max)?;
        String::from_utf8(self.take(length)?.to_vec()).ok()
    }

    /// Fails when anything is left: a reply is exactly what it says it is.
    fn finished(&self) -> Option<()> {
        (self.at == self.bytes.len()).then_some(())
    }
}

pub(super) fn font_head(precheck: bool) -> Vec<u8> {
    vec![FONT, u8::from(precheck)]
}

pub(super) fn open_head() -> Vec<u8> {
    vec![OPEN]
}

pub(super) fn page_head(table: usize, page: usize) -> Vec<u8> {
    let mut head = Writer::default();
    head.u8(PAGE).u32(table).u32(page);
    head.0
}

/// What a request carries, as the helper reads it.
pub(super) enum Request<'a> {
    Font {
        precheck: bool,
        bytes: &'a [u8],
    },
    Open {
        bytes: &'a [u8],
    },
    Page {
        table: usize,
        page: usize,
    },
    OfficeOpen {
        kind: OfficeKind,
        bytes: &'a [u8],
    },
    OfficePart {
        section: usize,
        page: u32,
        column_page: u32,
    },
    PdfOpen {
        bytes: &'a [u8],
    },
    PdfPage {
        page: usize,
    },
    PdfText {
        page: usize,
    },
    #[cfg(test)]
    Sql {
        statement: &'a [u8],
    },
}

pub(super) fn parse_request(request: &[u8]) -> Option<Request<'_>> {
    let mut reader = Reader::new(request);
    match reader.u8()? {
        FONT => {
            let precheck = reader.u8()? == 1;
            Some(Request::Font {
                precheck,
                bytes: &request[reader.at..],
            })
        }
        OPEN => Some(Request::Open {
            bytes: &request[1..],
        }),
        PAGE => {
            let table = reader.u32()?;
            let page = reader.u32()?;
            reader.finished()?;
            Some(Request::Page { table, page })
        }
        OFFICE_OPEN => {
            let kind = OfficeKind::from_code(reader.u8()?)?;
            Some(Request::OfficeOpen {
                kind,
                bytes: &request[reader.at..],
            })
        }
        OFFICE_PART => {
            let section = reader.u32()?;
            let page = u32::try_from(reader.u32()?).ok()?;
            let column_page = u32::try_from(reader.u32()?).ok()?;
            reader.finished()?;
            Some(Request::OfficePart {
                section,
                page,
                column_page,
            })
        }
        PDF_OPEN => Some(Request::PdfOpen {
            bytes: &request[1..],
        }),
        PDF_PAGE => {
            let page = reader.u32()?;
            reader.finished()?;
            Some(Request::PdfPage { page })
        }
        PDF_TEXT => {
            let page = reader.u32()?;
            reader.finished()?;
            Some(Request::PdfText { page })
        }
        #[cfg(test)]
        SQL => Some(Request::Sql {
            statement: &request[1..],
        }),
        _ => None,
    }
}

fn op(writer: &mut Writer, op: &Op) {
    match *op {
        Op::Move(x, y) => writer.u8(0).f32(x).f32(y),
        Op::Line(x, y) => writer.u8(1).f32(x).f32(y),
        Op::Quad(values) => {
            writer.u8(2);
            values
                .iter()
                .fold(writer, |writer, value| writer.f32(*value))
        }
        Op::Cubic(values) => {
            writer.u8(3);
            values
                .iter()
                .fold(writer, |writer, value| writer.f32(*value))
        }
        Op::Close => writer.u8(4),
    };
}

fn read_op(reader: &mut Reader<'_>) -> Option<Op> {
    fn floats<const N: usize>(reader: &mut Reader<'_>) -> Option<[f32; N]> {
        let mut values = [0.0; N];
        for value in &mut values {
            *value = reader.f32()?;
        }
        Some(values)
    }
    Some(match reader.u8()? {
        0 => {
            let [x, y] = floats(reader)?;
            Op::Move(x, y)
        }
        1 => {
            let [x, y] = floats(reader)?;
            Op::Line(x, y)
        }
        2 => Op::Quad(floats(reader)?),
        3 => Op::Cubic(floats(reader)?),
        4 => Op::Close,
        _ => return None,
    })
}

pub(super) fn font_reply(reply: &Result<Raw, Refusal>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(refusal) => {
            writer.u8(0).u8(*refusal as u8);
        }
        Ok(raw) => {
            writer.u8(1).f32(raw.units_per_em).u32(raw.glyphs.len());
            for (ch, glyph) in &raw.glyphs {
                writer
                    .u32(*ch as usize)
                    .f32(glyph.advance)
                    .u32(glyph.ops.len());
                for command in &glyph.ops {
                    op(&mut writer, command);
                }
            }
        }
    }
    writer.0
}

/// `None` when the reply is not one a helper could have written.
pub(super) fn read_font_reply(reply: &[u8]) -> Option<Result<Raw, Refusal>> {
    let mut reader = Reader::new(reply);
    if reader.u8()? == 0 {
        let refusal = Refusal::from_code(reader.u8()?)?;
        reader.finished()?;
        return Some(Err(refusal));
    }
    let units_per_em = reader.f32()?;
    let count = reader.u32()?;
    if count > MAX_GLYPHS {
        return None;
    }
    let mut glyphs = BTreeMap::new();
    for _ in 0..count {
        let ch = char::from_u32(u32::try_from(reader.u32()?).ok()?)?;
        let advance = reader.f32()?;
        let length = reader.u32()?;
        if length > MAX_OPS {
            return None;
        }
        let ops = (0..length)
            .map(|_| read_op(&mut reader))
            .collect::<Option<Vec<_>>>()?;
        glyphs.insert(ch, RawGlyph { advance, ops });
    }
    reader.finished()?;
    Some(Ok(Raw {
        units_per_em,
        glyphs,
    }))
}

pub(super) fn open_reply(reply: &Result<&[Table], DatabaseError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(error.code());
        }
        Ok(tables) => {
            writer.u8(1).u32(tables.len());
            for table in *tables {
                writer
                    .text(&table.name)
                    .u32(table.count)
                    .u8(u8::from(table.without_rowid));
            }
        }
    }
    writer.0
}

pub(super) fn read_open_reply(reply: &[u8]) -> Option<Result<Vec<Table>, DatabaseError>> {
    let mut reader = Reader::new(reply);
    if reader.u8()? == 0 {
        let error = DatabaseError::from_code(reader.u8()?)?;
        reader.finished()?;
        return Some(Err(error));
    }
    let count = reader.u32()?;
    if count > MAX_TABLES {
        return None;
    }
    let tables = (0..count)
        .map(|_| {
            Some(Table {
                name: reader.text()?,
                count: reader.u32()?,
                without_rowid: reader.u8()? == 1,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    reader.finished()?;
    Some(Ok(tables))
}

pub(super) fn office_head(kind: OfficeKind) -> Vec<u8> {
    vec![OFFICE_OPEN, kind as u8]
}

pub(super) fn part_head(section: usize, page: u32, column_page: u32) -> Vec<u8> {
    let mut head = Writer::default();
    head.u8(OFFICE_PART)
        .u32(section)
        .u32(page as usize)
        .u32(column_page as usize);
    head.0
}

pub(super) fn pdf_head() -> Vec<u8> {
    vec![PDF_OPEN]
}

pub(super) fn pdf_page_head(page: usize) -> Vec<u8> {
    let mut head = Writer::default();
    head.u8(PDF_PAGE).u32(page);
    head.0
}

pub(super) fn pdf_text_head(page: usize) -> Vec<u8> {
    let mut head = Writer::default();
    head.u8(PDF_TEXT).u32(page);
    head.0
}

pub(super) fn outline_reply(reply: Result<&Outline, &OfficeError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(*error as u8);
        }
        Ok(outline) => {
            writer
                .u8(1)
                .u8(outline.kind as u8)
                .u8(u8::from(outline.truncated))
                .u32(outline.sections.len());
            for section in &outline.sections {
                writer
                    .text(&section.title)
                    .u32(section.rows as usize)
                    .u32(section.columns as usize)
                    .u32(section.pages as usize);
            }
        }
    }
    writer.0
}

pub(super) fn read_outline_reply(reply: &[u8]) -> Option<Result<Outline, OfficeError>> {
    let mut reader = Reader::new(reply);
    if reader.u8()? == 0 {
        let error = OfficeError::from_code(reader.u8()?)?;
        reader.finished()?;
        return Some(Err(error));
    }
    let kind = OfficeKind::from_code(reader.u8()?)?;
    let truncated = reader.u8()? == 1;
    let count = reader.u32()?;
    // The viewer indexes the first section, and its arithmetic trusts the extents.
    let sections = match kind {
        OfficeKind::Word => 1,
        OfficeKind::Workbook => office::MAX_SHEETS,
        OfficeKind::Presentation => office::MAX_SLIDES,
    };
    if count == 0 || count > sections {
        return None;
    }
    let bounded = |reader: &mut Reader<'_>, max: u32| {
        u32::try_from(reader.u32()?)
            .ok()
            .filter(|value| *value <= max)
    };
    let sections = (0..count)
        .map(|_| {
            Some(Section {
                title: reader.text_within(office::MAX_TITLE_BYTES)?,
                rows: bounded(&mut reader, office::MAX_ROWS)?,
                columns: bounded(&mut reader, office::MAX_COLUMNS)?,
                pages: bounded(&mut reader, office::MAX_ROWS)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    reader.finished()?;
    Some(Ok(Outline {
        kind,
        truncated,
        sections,
    }))
}

fn cells(writer: &mut Writer, rows: &[Vec<String>]) {
    writer.u32(rows.len());
    for row in rows {
        writer.u32(row.len());
        for cell in row {
            writer.text(cell);
        }
    }
}

fn read_cells(
    reader: &mut Reader<'_>,
    max_rows: usize,
    max_columns: usize,
    max_cell: usize,
) -> Option<Vec<Vec<String>>> {
    let count = reader.u32()?;
    if count > max_rows {
        return None;
    }
    (0..count)
        .map(|_| {
            let columns = reader.u32()?;
            if columns > max_columns {
                return None;
            }
            (0..columns).map(|_| reader.text_within(max_cell)).collect()
        })
        .collect()
}

fn read_block(reader: &mut Reader<'_>) -> Option<Block> {
    let paragraph = office::MAX_PARAGRAPH_BYTES;
    Some(match reader.u8()? {
        0 => Block::Heading {
            level: reader.u8()?,
            text: reader.text_within(paragraph)?,
        },
        1 => Block::Paragraph(reader.text_within(paragraph)?),
        2 => Block::Item {
            // The viewer indents by the level.
            level: reader.u8()?.min(8),
            text: reader.text_within(paragraph)?,
        },
        3 => Block::Table(read_cells(
            reader,
            office::TABLE_ROWS_PER_BLOCK,
            office::MAX_TABLE_COLUMNS,
            office::MAX_TABLE_CELL_BYTES,
        )?),
        _ => return None,
    })
}

/// One page of blocks. The reader closes a page before a further block would take it past either
/// page limit, so only a block alone on its page may be larger.
fn read_blocks(reader: &mut Reader<'_>) -> Option<Vec<Block>> {
    // Every block weighs at least one.
    let count = reader.u32().filter(|count| *count <= office::PAGE_WEIGHT)?;
    let (mut weight, mut text) = (0, 0);
    (0..count)
        .map(|index| {
            let block = read_block(reader)?;
            weight += block.weight();
            text += block.text_bytes();
            (index == 0 || (weight <= office::PAGE_WEIGHT && text <= office::PAGE_TEXT))
                .then_some(block)
        })
        .collect()
}

pub(super) fn part_reply(reply: Result<Part, OfficeError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(_) => {
            writer.u8(0);
        }
        Ok(Part::Blocks(blocks)) => {
            writer.u8(1).u32(blocks.len());
            for block in &blocks {
                match block {
                    Block::Heading { level, text } => {
                        writer.u8(0).u8(*level).text(text);
                    }
                    Block::Paragraph(text) => {
                        writer.u8(1).text(text);
                    }
                    Block::Item { level, text } => {
                        writer.u8(2).u8(*level).text(text);
                    }
                    Block::Table(rows) => {
                        writer.u8(3);
                        cells(&mut writer, rows);
                    }
                }
            }
        }
        Ok(Part::Grid {
            first_row,
            first_column,
            rows,
        }) => {
            writer
                .u8(2)
                .u32(first_row as usize)
                .u32(first_column as usize);
            cells(&mut writer, &rows);
        }
    }
    writer.0
}

/// `None` for a refusal as well as for a reply no helper writes.
pub(super) fn read_part_reply(reply: &[u8]) -> Option<Part> {
    let mut reader = Reader::new(reply);
    let part = match reader.u8()? {
        1 => Part::Blocks(read_blocks(&mut reader)?),
        2 => {
            let first_row = u32::try_from(reader.u32()?)
                .ok()
                .filter(|row| *row < office::MAX_ROWS)?;
            let first_column = u32::try_from(reader.u32()?)
                .ok()
                .filter(|column| *column < office::MAX_COLUMNS)?;
            let rows = read_cells(
                &mut reader,
                office::ROW_PAGE as usize,
                office::COLUMN_PAGE as usize,
                office::MAX_CELL_BYTES,
            )?;
            // All of a workbook's cell text is under one budget, so a page of it is too.
            if rows.iter().flatten().map(String::len).sum::<usize>() > office::MAX_CELL_TEXT {
                return None;
            }
            Part::Grid {
                first_row,
                first_column,
                rows,
            }
        }
        _ => return None,
    };
    reader.finished()?;
    Some(part)
}

pub(super) fn pdf_reply(reply: Result<usize, &PdfError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(*error as u8);
        }
        Ok(pages) => {
            writer.u8(1).u32(pages);
        }
    }
    writer.0
}

pub(super) fn read_pdf_reply(reply: &[u8]) -> Option<Result<usize, PdfError>> {
    let mut reader = Reader::new(reply);
    let result = if reader.u8()? == 0 {
        Err(PdfError::from_code(reader.u8()?)?)
    } else {
        Ok(reader
            .u32()
            .filter(|pages| (1..=MAX_PDF_PAGES).contains(pages))?)
    };
    reader.finished()?;
    Some(result)
}

pub(super) fn pdf_page_reply(reply: Result<&PageImage, &PdfError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(*error as u8);
        }
        Ok(image) => {
            writer.u8(1).f32(image.size.width).f32(image.size.height);
            writer.0.extend_from_slice(&image.png);
        }
    }
    writer.0
}

/// The page's size and its PNG bytes, which are checked as an image before anything decodes
/// them.
pub(super) fn read_pdf_page_reply(reply: &[u8]) -> Option<Result<PageImage, PdfError>> {
    let mut reader = Reader::new(reply);
    if reader.u8()? == 0 {
        let error = PdfError::from_code(reader.u8()?)?;
        reader.finished()?;
        return Some(Err(error));
    }
    let size = PageSize::checked(reader.f32()?, reader.f32()?)?;
    Some(Ok(PageImage {
        size,
        png: reply[reader.at..].to_vec(),
    }))
}

pub(super) fn pdf_text_reply(reply: Result<&PageWords, &PdfError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(*error as u8);
        }
        Ok(words) => {
            writer
                .u8(1)
                .f32(words.size.width)
                .f32(words.size.height)
                .text(&words.text);
        }
    }
    writer.0
}

/// A page's size and text: UTF-8 of at most [`MAX_PAGE_TEXT`] UTF-16 units.
pub(super) fn read_pdf_text_reply(reply: &[u8]) -> Option<Result<PageWords, PdfError>> {
    let mut reader = Reader::new(reply);
    let result = if reader.u8()? == 0 {
        Err(PdfError::from_code(reader.u8()?)?)
    } else {
        let size = PageSize::checked(reader.f32()?, reader.f32()?)?;
        let text = reader
            .text_within(MAX_PAGE_TEXT_BYTES)
            .filter(|text| text.encode_utf16().count() <= MAX_PAGE_TEXT)?;
        Ok(PageWords { size, text })
    };
    reader.finished()?;
    Some(result)
}

pub(super) fn page_reply(reply: &Result<Page, DatabaseError>) -> Vec<u8> {
    let mut writer = Writer::default();
    match reply {
        Err(error) => {
            writer.u8(0).u8(error.code());
        }
        Ok(page) => {
            writer.u8(1).u32(page.columns.len());
            for column in &page.columns {
                writer.text(column);
            }
            writer.u32(page.rows.len());
            for row in &page.rows {
                for cell in row {
                    writer.text(cell);
                }
            }
        }
    }
    writer.0
}

pub(super) fn read_page_reply(reply: &[u8]) -> Option<Result<Page, DatabaseError>> {
    let mut reader = Reader::new(reply);
    if reader.u8()? == 0 {
        let error = DatabaseError::from_code(reader.u8()?)?;
        reader.finished()?;
        return Some(Err(error));
    }
    let columns = reader.u32()?;
    if columns > MAX_COLUMNS {
        return None;
    }
    let names = (0..columns)
        .map(|_| reader.text())
        .collect::<Option<Vec<_>>>()?;
    let count = reader.u32()?;
    if count > MAX_ROWS {
        return None;
    }
    let rows = (0..count)
        .map(|_| {
            (0..columns)
                .map(|_| reader.text())
                .collect::<Option<Vec<_>>>()
        })
        .collect::<Option<Vec<_>>>()?;
    reader.finished()?;
    Some(Ok(Page {
        columns: names,
        rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Raw {
        let mut glyphs = BTreeMap::new();
        glyphs.insert(
            'A',
            RawGlyph {
                advance: 612.5,
                ops: vec![
                    Op::Move(0.0, 1.0),
                    Op::Line(2.0, 3.0),
                    Op::Quad([1.0, 2.0, 3.0, 4.0]),
                    Op::Cubic([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]),
                    Op::Close,
                ],
            },
        );
        Raw {
            units_per_em: 1000.0,
            glyphs,
        }
    }

    #[test]
    fn a_font_reply_round_trips() {
        let raw = sample();
        let bytes = font_reply(&Ok(raw.clone()));
        assert_eq!(read_font_reply(&bytes), Some(Ok(raw)));
        let refused = font_reply(&Err(Refusal::Stopped));
        assert_eq!(read_font_reply(&refused), Some(Err(Refusal::Stopped)));
    }

    #[test]
    fn a_font_reply_that_is_cut_short_or_padded_is_rejected() {
        let bytes = font_reply(&Ok(sample()));
        for cut in 0..bytes.len() {
            assert_eq!(read_font_reply(&bytes[..cut]), None, "cut at {cut}");
        }
        let mut padded = bytes;
        padded.push(0);
        assert_eq!(read_font_reply(&padded), None);
    }

    #[test]
    fn a_font_reply_cannot_claim_more_than_the_limits() {
        // 4 billion glyphs, 4 billion commands.
        let mut writer = Writer::default();
        writer.u8(1).f32(1000.0).u32(usize::MAX);
        assert_eq!(read_font_reply(&writer.0), None);
        let mut writer = Writer::default();
        writer
            .u8(1)
            .f32(1000.0)
            .u32(1)
            .u32(65)
            .f32(1.0)
            .u32(usize::MAX);
        assert_eq!(read_font_reply(&writer.0), None);
        // A character that is not one.
        let mut writer = Writer::default();
        writer.u8(1).f32(1000.0).u32(1).u32(0xD800).f32(1.0).u32(0);
        assert_eq!(read_font_reply(&writer.0), None);
    }

    #[test]
    fn database_replies_round_trip() {
        let tables = vec![
            Table {
                name: "odd \"name\"".to_owned(),
                count: 1_000_000,
                without_rowid: true,
            },
            Table {
                name: "t".to_owned(),
                count: 0,
                without_rowid: false,
            },
        ];
        let bytes = open_reply(&Ok(&tables));
        assert_eq!(
            read_open_reply(&bytes).and_then(Result::ok).as_deref(),
            Some(&tables[..])
        );
        let bytes = open_reply(&Err(DatabaseError::TableLimit));
        assert!(matches!(
            read_open_reply(&bytes),
            Some(Err(DatabaseError::TableLimit))
        ));
        let page = Page {
            columns: vec!["a".to_owned(), "b".to_owned()],
            rows: vec![vec!["1".to_owned(), "é".to_owned()]],
        };
        let bytes = page_reply(&Ok(page));
        let back = read_page_reply(&bytes).and_then(Result::ok).expect("page");
        assert_eq!(back.columns, ["a", "b"]);
        assert_eq!(back.rows, [["1", "é"]]);
    }

    #[test]
    fn a_page_reply_cannot_claim_more_than_the_limits() {
        let mut writer = Writer::default();
        writer.u8(1).u32(usize::MAX);
        assert!(read_page_reply(&writer.0).is_none());
        let mut writer = Writer::default();
        writer.u8(1).u32(1).text("a").u32(usize::MAX);
        assert!(read_page_reply(&writer.0).is_none());
        // A cell whose length runs past the buffer.
        let mut writer = Writer::default();
        writer.u8(1).u32(1).text("a").u32(1).u32(1_000_000);
        assert!(read_page_reply(&writer.0).is_none());
    }

    /// Whether the host takes the page a helper claims.
    fn takes(part: Part) -> bool {
        read_part_reply(&part_reply(Ok(part))).is_some()
    }

    /// Whether the host takes an outline of `count` sections each titled with `title` bytes.
    fn takes_outline(kind: OfficeKind, count: usize, title: usize) -> bool {
        let section = Section {
            title: "t".repeat(title),
            rows: 0,
            columns: 0,
            pages: 1,
        };
        let outline = Outline {
            kind,
            truncated: false,
            sections: vec![section; count],
        };
        read_outline_reply(&outline_reply(Ok(&outline))).is_some()
    }

    #[test]
    fn an_office_outline_cannot_claim_more_than_an_honest_helper_sends() {
        for (kind, most) in [
            (OfficeKind::Word, 1),
            (OfficeKind::Workbook, 100),
            (OfficeKind::Presentation, 500),
        ] {
            assert!(takes_outline(kind, most, 200), "{kind:?}");
            assert!(!takes_outline(kind, most + 1, 0), "{kind:?}");
            assert!(!takes_outline(kind, 1, 201), "{kind:?}");
        }
    }

    #[test]
    fn a_page_of_blocks_cannot_claim_more_than_an_honest_helper_sends() {
        let paragraph = |bytes: usize| Block::Paragraph("p".repeat(bytes));
        let table = |rows: usize, columns: usize, cell: usize| {
            Block::Table(vec![vec!["c".repeat(cell); columns]; rows])
        };
        let blocks = |blocks: Vec<Block>| takes(Part::Blocks(blocks));
        assert!(blocks(vec![paragraph(1); 60]));
        assert!(!blocks(vec![paragraph(1); 61]));
        // One block alone may be as large as the reader makes one, and no larger.
        assert!(blocks(vec![paragraph(128 * 1024)]));
        assert!(!blocks(vec![paragraph(128 * 1024 + 1)]));
        assert!(blocks(vec![table(50, 64, 1024)]));
        assert!(!blocks(vec![table(51, 1, 0)]));
        assert!(!blocks(vec![table(1, 65, 0)]));
        assert!(!blocks(vec![table(1, 1, 1025)]));
        // Together they stay within the page's rows and text.
        assert!(blocks(vec![table(30, 1, 0), table(30, 1, 0)]));
        assert!(!blocks(vec![table(30, 1, 0), table(31, 1, 0)]));
        assert!(blocks(vec![paragraph(100), table(1, 32, 1020)]));
        assert!(!blocks(vec![paragraph(200), table(1, 32, 1024)]));
        for heading in [
            Block::Heading {
                level: 1,
                text: "h".repeat(128 * 1024 + 1),
            },
            Block::Item {
                level: 1,
                text: "i".repeat(128 * 1024 + 1),
            },
        ] {
            assert!(!blocks(vec![heading]));
        }
    }

    #[test]
    fn a_page_of_cells_cannot_claim_more_than_an_honest_helper_sends() {
        let grid = |rows: usize, columns: usize, cell: usize| {
            takes(Part::Grid {
                first_row: 0,
                first_column: 0,
                rows: vec![vec!["c".repeat(cell); columns]; rows],
            })
        };
        assert!(grid(100, 50, 8));
        assert!(!grid(101, 1, 0));
        assert!(!grid(1, 51, 0));
        assert!(grid(1, 1, 4096));
        assert!(!grid(1, 1, 4097));
        // A workbook keeps 1 MiB of cell text in all.
        assert!(grid(16, 16, 4096));
        assert!(!grid(16, 17, 4096));
    }

    #[test]
    fn requests_parse_to_what_was_sent() {
        let mut font = font_head(true);
        font.extend([1, 2, 3]);
        assert!(matches!(
            parse_request(&font),
            Some(Request::Font {
                precheck: true,
                bytes: [1, 2, 3]
            })
        ));
        assert!(matches!(
            parse_request(&page_head(7, 9)),
            Some(Request::Page { table: 7, page: 9 })
        ));
        let mut open = open_head();
        open.extend([5]);
        assert!(matches!(
            parse_request(&open),
            Some(Request::Open { bytes: [5] })
        ));
        assert!(parse_request(&[]).is_none());
        assert!(parse_request(&[200]).is_none());
        assert!(parse_request(&[PAGE, 1]).is_none());
    }

    #[test]
    fn a_pdf_text_request_names_one_page() {
        assert!(matches!(
            parse_request(&pdf_text_head(3)),
            Some(Request::PdfText { page: 3 })
        ));
        let mut padded = pdf_text_head(3);
        padded.push(0);
        assert!(parse_request(&padded).is_none());
        assert!(parse_request(&pdf_text_head(3)[..3]).is_none());
    }

    const LETTER: PageSize = PageSize {
        width: 612.0,
        height: 792.0,
    };

    fn words(text: &str) -> PageWords {
        PageWords {
            size: LETTER,
            text: text.to_owned(),
        }
    }

    fn read_text(reply: &[u8]) -> Option<Result<(PageSize, String), PdfError>> {
        read_pdf_text_reply(reply).map(|reply| reply.map(|words| (words.size, words.text)))
    }

    #[test]
    fn a_pdf_text_reply_round_trips_and_is_bounded() {
        let text = "First page\nnext — line";
        let bytes = pdf_text_reply(Ok(&words(text)));
        assert_eq!(read_text(&bytes), Some(Ok((LETTER, text.to_owned()))));
        assert_eq!(
            read_text(&pdf_text_reply(Err(&PdfError::Page))),
            Some(Err(PdfError::Page))
        );
        for cut in 0..bytes.len() {
            assert_eq!(read_text(&bytes[..cut]), None, "cut at {cut}");
        }
        let mut padded = bytes;
        padded.push(0);
        assert_eq!(read_text(&padded), None);
        // Counted as TS counts it: a whole page of two-byte characters reads, one unit past
        // what a page may answer does not.
        let wide = "é".repeat(MAX_PAGE_TEXT);
        assert_eq!(
            read_text(&pdf_text_reply(Ok(&words(&wide)))),
            Some(Ok((LETTER, wide)))
        );
        let long = "a".repeat(MAX_PAGE_TEXT + 1);
        assert_eq!(read_text(&pdf_text_reply(Ok(&words(&long)))), None);
        // A length past the byte bound is refused before anything is read.
        let mut writer = Writer::default();
        writer
            .u8(1)
            .f32(612.0)
            .f32(792.0)
            .u32(MAX_PAGE_TEXT_BYTES + 1);
        assert_eq!(read_text(&writer.0), None);
        // Bytes that are not text.
        let mut writer = Writer::default();
        writer.u8(1).f32(612.0).f32(792.0).u32(2).u8(0xC3).u8(0x28);
        assert_eq!(read_text(&writer.0), None);
    }

    #[test]
    fn a_pdf_page_reply_carries_a_size_a_page_can_have() {
        let image = PageImage {
            size: LETTER,
            png: b"\x89PNG".to_vec(),
        };
        let read = read_pdf_page_reply(&pdf_page_reply(Ok(&image)))
            .expect("reads")
            .expect("a page");
        assert_eq!((read.size, read.png), (LETTER, image.png));
        assert!(matches!(
            read_pdf_page_reply(&pdf_page_reply(Err(&PdfError::Page))),
            Some(Err(PdfError::Page))
        ));
        for (width, height) in [
            (0.0, 792.0),
            (-612.0, 792.0),
            (f32::NAN, 792.0),
            (f32::INFINITY, 792.0),
            (1.0, 4097.0),
        ] {
            let mut writer = Writer::default();
            writer.u8(1).f32(width).f32(height);
            assert!(read_pdf_page_reply(&writer.0).is_none(), "{width}x{height}");
            let mut writer = Writer::default();
            writer.u8(1).f32(width).f32(height).u32(0);
            assert!(read_pdf_text_reply(&writer.0).is_none(), "{width}x{height}");
        }
        assert!(read_pdf_page_reply(&[1, 0, 0]).is_none());
    }
}
