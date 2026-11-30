//! How much work ttf-parser does to outline a glyph, counted before it runs.
//!
//! This is a fast path, not the safety boundary: it predicts the work from the tables, and a
//! prediction can always be made to disagree with the real parser. The font is decoded in a helper
//! process that is killed at a deadline (`super::remote`); this only refuses the common bombs in
//! milliseconds instead of letting them run to that deadline. Its mistakes in the refusing
//! direction hide a font that would draw; in the other direction they cost one deadline.
//!
//! ttf-parser bounds nesting (composite glyphs 32 deep, subroutines 10 deep) but not fan-out, and
//! its outline callbacks cannot stop it, so a glyph made of K references to a glyph made of K
//! references expands to K^depth outlines from a few KB. This walks the same references on the
//! raw tables: `glyf` composites are summed over their reference graph, and CFF charstrings are
//! dry-run with a step budget, with every reuse counted either way.

use std::collections::HashMap;

use ttf_parser::{Face, GlyphId, Tag};

/// Points a `glyf` glyph may expand to, counting every reuse of a component. The command limit
/// is 4,096; four times that covers curves that need no command.
pub(super) const GLYF_LIMIT: u64 = 16_384;
/// Charstring tokens a CFF glyph may execute, counting every subroutine call: a few ms.
pub(super) const CFF_LIMIT: u64 = 250_000;
/// ttf-parser stops composite glyphs at this depth.
const COMPOSITE_DEPTH: u8 = 32;
/// ttf-parser stops subroutine calls at this depth.
const SUBROUTINE_DEPTH: u8 = 10;
const STACK: usize = 513;

/// Weights are in points (`glyf`) or charstring tokens (CFF). `u64::MAX` is what cannot be bounded:
/// a cycle, malformed references, or an accent composite.
pub(super) const UNBOUNDED: u64 = u64::MAX;

pub(super) enum GlyphWork<'a> {
    Glyf(Glyf<'a>),
    Cff(Cff<'a>),
    /// A CFF table this cannot read: nothing about its work is known.
    Unreadable,
    /// Bitmap or SVG-only fonts: no outlines to expand.
    Nothing,
}

impl<'a> GlyphWork<'a> {
    pub(super) fn new(face: &Face<'a>) -> Self {
        let table = |tag: &[u8; 4]| face.raw_face().table(Tag::from_bytes(tag));
        if let Some(glyf) = table(b"glyf") {
            return Self::Glyf(Glyf::new(face, glyf, table(b"loca")));
        }
        for (tag, wide) in [(b"CFF ", false), (b"CFF2", true)] {
            if let Some(data) = table(tag) {
                return Cff::new(data, wide).map_or(Self::Unreadable, Self::Cff);
            }
        }
        Self::Nothing
    }

    /// What outlining `id` expands to, against [`GlyphWork::limit`].
    pub(super) fn of(&mut self, id: GlyphId) -> u64 {
        match self {
            Self::Glyf(glyf) => glyf.weigh(id, 0),
            Self::Cff(cff) => cff.glyph(id),
            Self::Unreadable => UNBOUNDED,
            Self::Nothing => 0,
        }
    }

    pub(super) fn limit(&self) -> u64 {
        match self {
            Self::Cff(_) => CFF_LIMIT,
            _ => GLYF_LIMIT,
        }
    }
}

pub(super) struct Glyf<'a> {
    glyf: &'a [u8],
    loca: Option<ttf_parser::loca::Table<'a>>,
    known: HashMap<u16, u64>,
}

impl<'a> Glyf<'a> {
    fn new(face: &Face<'a>, glyf: &'a [u8], loca: Option<&'a [u8]>) -> Self {
        let tables = face.tables();
        Self {
            glyf,
            loca: loca.and_then(|data| {
                ttf_parser::loca::Table::parse(
                    tables.maxp.number_of_glyphs,
                    tables.head.index_to_location_format,
                    data,
                )
            }),
            known: HashMap::new(),
        }
    }

    fn weigh(&mut self, id: GlyphId, depth: u8) -> u64 {
        if let Some(weight) = self.known.get(&id.0) {
            return *weight;
        }
        if depth > COMPOSITE_DEPTH {
            return UNBOUNDED;
        }
        // A cycle meets this entry again while it is being weighed.
        self.known.insert(id.0, UNBOUNDED);
        let weight = self.measure(id, depth).unwrap_or(UNBOUNDED);
        self.known.insert(id.0, weight);
        weight
    }

    fn measure(&mut self, id: GlyphId, depth: u8) -> Option<u64> {
        let Some(data) = self
            .loca?
            .glyph_range(id)
            .and_then(|range| self.glyf.get(range))
            .filter(|data| !data.is_empty())
        else {
            return Some(0);
        };
        let contours = i16::from_be_bytes(data.get(0..2)?.try_into().ok()?);
        if contours >= 0 {
            let contours = usize::try_from(contours).ok()?;
            if contours == 0 {
                return Some(0);
            }
            let last = data.get(10 + 2 * (contours - 1)..)?.get(..2)?;
            return Some(
                u64::from(u16::from_be_bytes(last.try_into().ok()?)) + 1 + contours as u64,
            );
        }
        let mut weight = 1_u64;
        let mut at = 10;
        loop {
            let flags = u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?);
            let component = u16::from_be_bytes(data.get(at + 2..at + 4)?.try_into().ok()?);
            // ttf-parser loops over a component whatever it points at, so one that names no glyph
            // still costs a step: K references to nothing are K steps, not 0.
            weight = weight.saturating_add(self.weigh(GlyphId(component), depth + 1).max(1));
            at += 4 + if flags & 0x0001 != 0 { 4 } else { 2 };
            at += match flags {
                f if f & 0x0008 != 0 => 2,
                f if f & 0x0040 != 0 => 4,
                f if f & 0x0080 != 0 => 8,
                _ => 0,
            };
            if flags & 0x0020 == 0 || weight == UNBOUNDED {
                return Some(weight);
            }
        }
    }
}

/// An INDEX: `count` objects whose end offsets are `offset_size` bytes each.
#[derive(Clone, Copy)]
struct Index {
    count: usize,
    offset_size: usize,
    offsets_at: usize,
    /// Where offset 1 points: object `i` is `table[data_at + offset(i)..data_at + offset(i + 1)]`.
    data_at: usize,
    end: usize,
}

impl Index {
    fn parse(table: &[u8], at: usize, wide: bool) -> Option<Self> {
        let head = if wide { 4 } else { 2 };
        let count = number(table, at, head)?;
        if count == 0 {
            return Some(Self {
                count,
                offset_size: 1,
                offsets_at: at + head,
                data_at: at + head,
                end: at + head,
            });
        }
        let offset_size = usize::from(*table.get(at + head)?);
        if !(1..=4).contains(&offset_size) {
            return None;
        }
        let offsets_at = at + head + 1;
        let data_at = offsets_at.checked_add(count.checked_add(1)?.checked_mul(offset_size)?)? - 1;
        let mut index = Self {
            count,
            offset_size,
            offsets_at,
            data_at,
            end: 0,
        };
        index.end = data_at.checked_add(index.offset(table, count)?)?;
        (index.end <= table.len()).then_some(index)
    }

    fn offset(&self, table: &[u8], at: usize) -> Option<usize> {
        number(
            table,
            self.offsets_at + at * self.offset_size,
            self.offset_size,
        )
    }

    fn get<'a>(&self, table: &'a [u8], at: usize) -> Option<&'a [u8]> {
        if at >= self.count {
            return None;
        }
        let start = self.data_at.checked_add(self.offset(table, at)?)?;
        let end = self.data_at.checked_add(self.offset(table, at + 1)?)?;
        table.get(start..end)
    }

    /// Subroutine numbers are stored less this.
    fn bias(&self) -> i64 {
        match self.count {
            0..1240 => 107,
            1240..33_900 => 1131,
            _ => 32_768,
        }
    }
}

fn number(table: &[u8], at: usize, size: usize) -> Option<usize> {
    table
        .get(at..at.checked_add(size)?)?
        .iter()
        .try_fold(0_usize, |value, byte| {
            value.checked_mul(256)?.checked_add(usize::from(*byte))
        })
}

/// DICT entries: operator (`12 x` is `1200 + x`) and its integer operands.
fn dict(data: &[u8]) -> Option<Vec<(u16, Vec<i64>)>> {
    let mut entries = Vec::new();
    let mut operands = Vec::new();
    let mut at = 0;
    while let Some(&byte) = data.get(at) {
        at += 1;
        match byte {
            0..=27 => {
                let operator = if byte == 12 {
                    at += 1;
                    1200 + u16::from(*data.get(at - 1)?)
                } else {
                    u16::from(byte)
                };
                entries.push((operator, std::mem::take(&mut operands)));
            }
            28 => {
                operands.push(i64::from(i16::from_be_bytes(
                    data.get(at..at + 2)?.try_into().ok()?,
                )));
                at += 2;
            }
            29 => {
                operands.push(i64::from(i32::from_be_bytes(
                    data.get(at..at + 4)?.try_into().ok()?,
                )));
                at += 4;
            }
            30 => {
                // A real number: nibbles until 0xf. Its value is never a table offset.
                while data
                    .get(at)
                    .is_some_and(|byte| byte & 0x0f != 0x0f && byte >> 4 != 0x0f)
                {
                    at += 1;
                }
                at += 1;
                operands.push(0);
            }
            32..=246 => operands.push(i64::from(byte) - 139),
            247..=250 => {
                operands.push((i64::from(byte) - 247) * 256 + i64::from(*data.get(at)?) + 108);
                at += 1;
            }
            251..=254 => {
                operands.push(-(i64::from(byte) - 251) * 256 - i64::from(*data.get(at)?) - 108);
                at += 1;
            }
            _ => return None,
        }
        if operands.len() > STACK {
            return None;
        }
    }
    Some(entries)
}

/// A DICT operator's operands. Both parsers keep the last entry for a repeated operator, as
/// ttf-parser's `parse_top_dict` and `parse_private_dict` overwrite on each one.
fn last(entries: &[(u16, Vec<i64>)], operator: u16) -> Option<&[i64]> {
    entries
        .iter()
        .rev()
        .find(|(found, _)| *found == operator)
        .map(|(_, operands)| operands.as_slice())
}

/// The first entry for an operator: what ttf-parser's Font DICT and CFF2 Private DICT readers
/// stop at.
fn first(entries: &[(u16, Vec<i64>)], operator: u16) -> Option<&[i64]> {
    entries
        .iter()
        .find(|(found, _)| *found == operator)
        .map(|(_, operands)| operands.as_slice())
}

/// ttf-parser's `parse_offset`: exactly one non-negative operand.
fn offset_of(operands: Option<&[i64]>) -> Option<usize> {
    match operands? {
        [value] => usize::try_from(*value as i32).ok(),
        _ => None,
    }
}

/// ttf-parser's `parse_range`: a size and an offset.
fn range_of(operands: Option<&[i64]>) -> Option<(usize, usize)> {
    match operands? {
        [size, at] => {
            let size = usize::try_from(*size as i32).ok()?;
            let at = usize::try_from(*at as i32).ok()?;
            at.checked_add(size)?;
            Some((at, size))
        }
        _ => None,
    }
}

pub(super) struct Cff<'a> {
    table: &'a [u8],
    charstrings: Index,
    global: Index,
    /// One entry per font DICT for a CID-keyed font; otherwise the font's only local subroutines
    /// (ttf-parser reads CFF2's from the first font DICT that has any and ignores FDSelect).
    local: Vec<Option<Index>>,
    /// Glyph to font DICT, from FDSelect, at its table offset. CID-keyed CFF only.
    select: Option<usize>,
    glyphs: usize,
}

/// A SID-keyed font's local subroutines, from the Top DICT's Private DICT. The outer `None` is a
/// table ttf-parser does not accept.
fn sid_local(table: &[u8], top: &[(u16, Vec<i64>)]) -> Option<Option<Index>> {
    let Some((at, size)) = range_of(last(top, 18)) else {
        return Some(None);
    };
    let private = dict(table.get(at..at + size)?)?;
    Some(match offset_of(last(&private, 19)) {
        Some(subrs) => Some(Index::parse(table, at.checked_add(subrs)?, false)?),
        None => None,
    })
}

/// A CID-keyed font's local subroutines for one font DICT: the first Private it names.
fn cid_local(table: &[u8], font: &[u8]) -> Option<Index> {
    let font = dict(font)?;
    let (at, size) = range_of(first(&font, 18))?;
    let private = dict(table.get(at..at + size)?)?;
    Index::parse(
        table,
        at.checked_add(offset_of(last(&private, 19))?)?,
        false,
    )
}

/// CFF2's local subroutines: those of the first font DICT whose Private DICT has any.
fn cff2_local(table: &[u8], top: &[(u16, Vec<i64>)]) -> Option<Option<Index>> {
    let Some(array) = offset_of(last(top, 1236)) else {
        return Some(None);
    };
    let fonts = Index::parse(table, array, true)?;
    for font in 0..fonts.count {
        let Some(font) = fonts.get(table, font).and_then(dict) else {
            continue;
        };
        let Some((at, size)) = range_of(first(&font, 18)) else {
            continue;
        };
        let private = dict(table.get(at..at + size)?)?;
        if let Some(subrs) = offset_of(first(&private, 19)) {
            return Some(Some(Index::parse(table, at.checked_add(subrs)?, true)?));
        }
    }
    Some(None)
}

impl<'a> Cff<'a> {
    fn new(table: &'a [u8], wide: bool) -> Option<Self> {
        let header = usize::from(*table.get(2)?);
        let (top, global_at) = if wide {
            let length = number(table, 3, 2)?;
            // ttf-parser starts at byte 5 however small the header size says it is.
            let start = header.max(5);
            (
                table.get(start..start.checked_add(length)?)?,
                start + length,
            )
        } else {
            let start = header.max(4);
            let names = Index::parse(table, start, false)?;
            let tops = Index::parse(table, names.end, false)?;
            let strings = Index::parse(table, tops.end, false)?;
            (tops.get(table, 0)?, strings.end)
        };
        let global = Index::parse(table, global_at, wide)?;
        let top = dict(top)?;
        let charstrings = Index::parse(table, offset_of(last(&top, 17))?, wide)?;
        let (local, select) = if wide {
            (vec![cff2_local(table, &top)?], None)
        } else if top.iter().any(|(operator, _)| *operator == 1230) {
            // A CID-keyed font (it has a ROS): FDArray and FDSelect are required.
            let fonts = Index::parse(table, offset_of(last(&top, 1236))?, false)?;
            let select = offset_of(last(&top, 1237))?;
            let local = (0..fonts.count.min(256))
                .map(|font| {
                    fonts
                        .get(table, font)
                        .and_then(|data| cid_local(table, data))
                })
                .collect();
            (local, Some(select))
        } else {
            (vec![sid_local(table, &top)?], None)
        };
        Some(Self {
            table,
            charstrings,
            global,
            local,
            select,
            glyphs: charstrings.count,
        })
    }

    /// The font DICT a glyph draws with, as ttf-parser's `FDSelect::font_dict_index` finds it.
    fn font_of(&self, id: GlyphId) -> Option<usize> {
        let gid = usize::from(id.0);
        let Some(at) = self.select else {
            return Some(0);
        };
        let table = self.table;
        match *table.get(at)? {
            0 => {
                // An array with one entry per glyph.
                (gid < self.glyphs)
                    .then(|| table.get(at + 1 + gid).copied().map(usize::from))
                    .flatten()
            }
            3 => {
                let ranges = number(table, at + 1, 2)?;
                if ranges == 0 {
                    return None;
                }
                let mut place = at + 3;
                let mut previous = number(table, place, 2)?;
                let mut font = number(table, place + 2, 1)?;
                place += 3;
                for _ in 0..ranges {
                    let next = number(table, place, 2)?;
                    if (previous..next).contains(&gid) {
                        return Some(font);
                    }
                    font = number(table, place + 2, 1)?;
                    previous = next;
                    place += 3;
                }
                None
            }
            _ => None,
        }
    }

    /// Dry-runs the glyph's charstring as ttf-parser will, subroutines and shared operand stack
    /// included, counting tokens, and gives up at [`CFF_LIMIT`]: what a subroutine does depends on
    /// the operands its caller left, so calls cannot be summed ahead of time as `glyf` can.
    fn glyph(&self, id: GlyphId) -> u64 {
        let Some(font) = self.font_of(id) else {
            return UNBOUNDED;
        };
        let Some(body) = self.charstrings.get(self.table, usize::from(id.0)) else {
            return 0;
        };
        let mut run = Run::default();
        match self.exec(body, font, 0, &mut run) {
            Some(()) => run.steps,
            None => UNBOUNDED,
        }
    }

    fn call(&self, global: bool, font: usize, depth: u8, run: &mut Run) -> Option<()> {
        let number = run.stack.pop()?;
        if depth >= SUBROUTINE_DEPTH {
            // ttf-parser refuses the glyph here; no real font nests this deep.
            return None;
        }
        let index = if global {
            self.global
        } else {
            self.local.get(font).copied().flatten()?
        };
        let at = usize::try_from(number.checked_add(index.bias())?).ok()?;
        self.exec(index.get(self.table, at)?, font, depth + 1, run)
    }

    fn exec(&self, body: &[u8], font: usize, depth: u8, run: &mut Run) -> Option<()> {
        let mut at = 0;
        while let Some(&byte) = body.get(at) {
            at += 1;
            run.steps += 1;
            if run.steps > CFF_LIMIT || run.stack.len() > STACK {
                return None;
            }
            match byte {
                32..=246 => run.stack.push(i64::from(byte) - 139),
                247..=250 => {
                    run.stack
                        .push((i64::from(byte) - 247) * 256 + i64::from(*body.get(at)?) + 108);
                    at += 1;
                }
                251..=254 => {
                    run.stack
                        .push(-(i64::from(byte) - 251) * 256 - i64::from(*body.get(at)?) - 108);
                    at += 1;
                }
                28 => {
                    run.stack.push(i64::from(i16::from_be_bytes(
                        body.get(at..at + 2)?.try_into().ok()?,
                    )));
                    at += 2;
                }
                255 => {
                    run.stack.push(
                        i64::from(i32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?)) >> 16,
                    );
                    at += 4;
                }
                10 | 29 => {
                    self.call(byte == 29, font, depth, run)?;
                    if run.ended {
                        return Some(());
                    }
                }
                1 | 3 | 18 | 23 => {
                    run.stems += run.stack.len() / 2;
                    run.stack.clear();
                }
                19 | 20 => {
                    run.stems += run.stack.len() / 2;
                    run.stack.clear();
                    at += run.stems.div_ceil(8);
                }
                11 => return Some(()),
                14 => {
                    // With four or more operands this is `seac`: it draws two other glyphs by
                    // character code, which is not followed.
                    if run.stack.len() >= 4 {
                        return None;
                    }
                    run.ended = true;
                    return Some(());
                }
                12 => {
                    at += 1;
                    run.stack.clear();
                }
                _ => run.stack.clear(),
            }
        }
        Some(())
    }
}

#[derive(Default)]
struct Run {
    steps: u64,
    stack: Vec<i64>,
    stems: usize,
    ended: bool,
}
