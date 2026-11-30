//! The bytes between a preview and the helper process that parses its font or database.
//!
//! Requests are a head (a tag and a few numbers) and a body (the file), replies are one buffer.
//! Every reader is bounds checked and every count is capped, because a reply is as untrusted as
//! the file that produced it: a helper that was fed a hostile file may say anything.

use std::collections::BTreeMap;

use super::{
    font::{Op, Raw, RawGlyph, Refusal},
    sqlite::{DatabaseError, Page, Table},
};

pub(super) const FONT: u8 = 1;
pub(super) const OPEN: u8 = 2;
pub(super) const PAGE: u8 = 3;
/// Runs a statement and counts its rows. Only the test helper answers it.
#[cfg(test)]
pub(super) const SQL: u8 = 9;

/// The largest reply the host accepts: a font's outlines or one page of cells, both bounded far
/// below this by what the helper produces.
pub(super) const MAX_REPLY: usize = 16 * 1024 * 1024;
const MAX_GLYPHS: usize = 512;
const MAX_OPS: usize = 4_100;
const MAX_TABLES: usize = 128;
const MAX_COLUMNS: usize = 64;
const MAX_ROWS: usize = 64;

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
        let length = self.u32()?;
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
}
