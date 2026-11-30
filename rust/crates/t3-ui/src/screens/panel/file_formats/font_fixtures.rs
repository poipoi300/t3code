//! Hand-built fonts for the preview tests: small tables whose weight, or whose cost to ttf-parser,
//! is chosen by the test. Nothing here is a fixture file.

use std::collections::HashMap;

pub(super) fn be16(value: i16) -> [u8; 2] {
    value.to_be_bytes()
}

pub(super) fn sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut font = vec![0, 1, 0, 0];
    font.extend((tables.len() as u16).to_be_bytes());
    font.extend([0; 6]);
    let mut offset = 12 + 16 * tables.len();
    for (tag, data) in tables {
        font.extend(*tag);
        font.extend(0_u32.to_be_bytes());
        font.extend((offset as u32).to_be_bytes());
        font.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in tables {
        font.extend(data);
        font.resize(font.len().next_multiple_of(4), 0);
    }
    font
}

pub(super) fn head_table() -> Vec<u8> {
    let mut head = vec![
        0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x5F, 0x0F, 0x3C, 0xF5, 0, 0,
    ];
    head.extend(1000_u16.to_be_bytes());
    head.extend([0; 16]);
    for value in [0, 0, 1000, 700] {
        head.extend(be16(value));
    }
    head.extend([0; 6]);
    head.extend(be16(1));
    head.extend(be16(0));
    head
}

pub(super) fn hhea_table() -> Vec<u8> {
    let mut hhea = vec![0, 1, 0, 0];
    hhea.extend(be16(800));
    hhea.extend(be16(-200));
    hhea.extend([0; 26]);
    hhea.extend(1_u16.to_be_bytes());
    hhea
}

pub(super) fn cff_index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut index = (items.len() as u16).to_be_bytes().to_vec();
    if items.is_empty() {
        return index;
    }
    index.push(4);
    let mut end = 1_u32;
    index.extend(end.to_be_bytes());
    for item in items {
        end += item.len() as u32;
        index.extend(end.to_be_bytes());
    }
    index.extend(items.concat());
    index
}

/// A number operand, which is one byte for what these charstrings use.
pub(super) fn int(value: i32) -> u8 {
    u8::try_from(value + 139).expect("a one byte operand")
}

/// One CFF glyph that calls local subroutine 0, which calls subroutine 1 `fanout` times, and
/// so on for `depth` subroutines, the last drawing a line. `cycle` makes the last call 0.
/// Each subroutine is under 300 bytes: this font is `fanout^depth` tokens.
pub(super) fn cff_font(fanout: usize, depth: usize, cycle: bool) -> Vec<u8> {
    let bias = 107;
    let subroutines = (0..depth)
        .map(|level| {
            let mut body = Vec::new();
            if level + 1 < depth || cycle {
                let target = if level + 1 < depth { level + 1 } else { 0 };
                for _ in 0..fanout {
                    body.extend([int(target as i32 - bias), 10]);
                }
            } else {
                body.extend([int(10), int(10), 5]);
            }
            body.push(11);
            body
        })
        .collect::<Vec<_>>();
    cff_with(vec![int(0), int(0), 21, int(-bias), 10, 14], &subroutines)
}

/// A CFF font of one glyph with the charstring `glyph` and local `subroutines`.
pub(super) fn cff_with(glyph: Vec<u8>, subroutines: &[Vec<u8>]) -> Vec<u8> {
    let header = vec![1, 0, 4, 1];
    let names = cff_index(&[b"Probe".to_vec()]);
    let strings = cff_index(&[]);
    let global = cff_index(&[]);
    let charstrings = cff_index(&[glyph]);
    let local = cff_index(subroutines);
    let top = |charstrings_at: u32, private_at: u32| {
        let mut top = vec![29];
        top.extend(charstrings_at.to_be_bytes());
        top.push(17);
        top.extend([29, 0, 0, 0, 6, 29]);
        top.extend(private_at.to_be_bytes());
        top.push(18);
        cff_index(&[top])
    };
    let fixed = header.len() + names.len() + top(0, 0).len() + strings.len() + global.len();
    let charstrings_at = fixed as u32;
    let private_at = charstrings_at + charstrings.len() as u32;
    let mut private = vec![29];
    private.extend(6_u32.to_be_bytes());
    private.push(19);
    sfnt(&[
        (
            b"CFF ",
            [
                header,
                names,
                top(charstrings_at, private_at),
                strings,
                global,
                charstrings,
                private,
                local,
            ]
            .concat(),
        ),
        (b"head", head_table()),
        (b"hhea", hhea_table()),
        (b"hmtx", vec![0x03, 0xE8, 0, 0]),
        (b"maxp", vec![0, 0, 0x50, 0, 0, 1]),
    ])
}

/// Glyph 0 is made of `fanout` copies of glyph 1, which is made of `fanout` copies of glyph 2,
/// and so on down to a triangle. Every glyph is a few bytes, and glyph 0 expands to
/// `fanout^depth` triangles. `cycle` has the last composite name glyph 0 instead.
pub(super) fn composite_font(fanout: usize, depth: usize, cycle: bool) -> Vec<u8> {
    let glyph_count = depth + 1;
    let mut triangle = Vec::new();
    triangle.extend(be16(1));
    for value in [0, 0, 1000, 700] {
        triangle.extend(be16(value));
    }
    triangle.extend(be16(2));
    triangle.extend(be16(0));
    triangle.extend([1, 1, 1, 0]);
    for value in [0, 500, 500, 0, 700, -1400] {
        triangle.extend(be16(value));
    }
    let mut glyphs = Vec::new();
    for level in 0..depth {
        let target = if cycle && level + 1 == depth {
            0
        } else {
            level + 1
        } as u16;
        let mut glyph = Vec::new();
        glyph.extend(be16(-1));
        for value in [0, 0, 1000, 700] {
            glyph.extend(be16(value));
        }
        for index in 0..fanout {
            let more = if index + 1 < fanout { 0x0020 } else { 0 };
            glyph.extend((0x0003_u16 | more).to_be_bytes());
            glyph.extend(target.to_be_bytes());
            glyph.extend([0; 4]);
        }
        glyphs.push(glyph);
    }
    glyphs.push(triangle);
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for glyph in &glyphs {
        loca.extend((glyf.len() as u32).to_be_bytes());
        glyf.extend(glyph);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend((glyf.len() as u32).to_be_bytes());
    let (head, hhea) = (head_table(), hhea_table());
    let mut maxp = vec![0, 1, 0, 0];
    maxp.extend((glyph_count as u16).to_be_bytes());
    maxp.extend([0; 26]);
    let mut hmtx = Vec::new();
    hmtx.extend(1000_u16.to_be_bytes());
    hmtx.extend(be16(0));
    hmtx.extend(vec![0; 2 * (glyph_count - 1)]);
    sfnt(&[
        (b"glyf", glyf),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
    ])
}

/// A CFF subroutine chain: subroutine `level` calls `level + 1` `fanout` times, the last draws a line.
pub(super) fn subroutine_chain(fanout: usize, depth: usize) -> Vec<Vec<u8>> {
    let bias = 107;
    (0..depth)
        .map(|level| {
            let mut body = Vec::new();
            if level + 1 < depth {
                for _ in 0..fanout {
                    body.extend([int(level as i32 + 1 - bias), 10]);
                }
            } else {
                body.extend([int(10), int(10), 5]);
            }
            body.push(11);
            body
        })
        .collect()
}

/// A glyph that moves, then calls local subroutine 0, then ends.
pub(super) fn calls_subroutine_zero() -> Vec<u8> {
    vec![int(0), int(0), 21, int(-107), 10, 14]
}

/// Where each named block of a table landed, from the table's first byte.
#[derive(Default)]
pub(super) struct Layout(HashMap<&'static str, u32>);

impl Layout {
    pub(super) fn at(&self, name: &str) -> u32 {
        self.0.get(name).copied().unwrap_or(0)
    }
}

/// A DICT operand that is always five bytes, so a DICT's length does not depend on its values.
pub(super) fn offset(value: u32) -> Vec<u8> {
    let mut operand = vec![29];
    operand.extend(value.to_be_bytes());
    operand
}

/// A Private DICT whose local subroutines follow it directly, then those subroutines.
pub(super) fn private_with(subroutines: &[Vec<u8>], wide: bool) -> Vec<u8> {
    let mut private = offset(6);
    private.push(19);
    private.extend(if wide {
        cff2_index(subroutines)
    } else {
        cff_index(subroutines)
    });
    private
}

/// A Font DICT naming the Private DICT of `size` bytes that starts at `at`.
pub(super) fn font_dict(size: u32, at: u32) -> Vec<u8> {
    [offset(size), offset(at), vec![18]].concat()
}

/// A Private DICT with no local subroutines.
pub(super) fn private_without_subroutines() -> Vec<u8> {
    let mut private = offset(0);
    private.push(20);
    private
}

/// A CFF2 INDEX: a four byte count.
pub(super) fn cff2_index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut index = (items.len() as u32).to_be_bytes().to_vec();
    if items.is_empty() {
        return index;
    }
    index.push(4);
    let mut end = 1_u32;
    index.extend(end.to_be_bytes());
    for item in items {
        end += item.len() as u32;
        index.extend(end.to_be_bytes());
    }
    index.extend(items.concat());
    index
}

/// The Top DICT and the blocks after the Global Subr INDEX, in order, of a table under test.
pub(super) struct Parts {
    pub top: Vec<u8>,
    pub blocks: Vec<(&'static str, Vec<u8>)>,
}

/// Builds `parts` twice: first to learn every size, then with the offsets they give. Everything
/// the parts hold that depends on an offset must be the same size whatever the offset is.
fn laid_out(start: impl Fn(usize) -> usize, parts: impl Fn(&Layout) -> Parts) -> (Parts, Layout) {
    let sizing = parts(&Layout::default());
    let mut layout = Layout::default();
    let mut at = start(sizing.top.len());
    for (name, data) in &sizing.blocks {
        layout.0.insert(name, at as u32);
        at += data.len();
    }
    let real = parts(&layout);
    assert_eq!(
        real.top.len(),
        sizing.top.len(),
        "a Top DICT of fixed size operands"
    );
    for ((_, sized), (_, built)) in sizing.blocks.iter().zip(&real.blocks) {
        assert_eq!(sized.len(), built.len(), "blocks of fixed size");
    }
    (real, layout)
}

/// A CFF table: the header, Name, Top DICT, String and Global Subr INDEXes, then the blocks.
pub(super) fn cff1_table(parts: impl Fn(&Layout) -> Parts) -> Vec<u8> {
    let header = vec![1, 0, 4, 1];
    let names = cff_index(&[b"Probe".to_vec()]);
    let strings = cff_index(&[]);
    let global = cff_index(&[]);
    let fixed = header.len() + names.len() + strings.len() + global.len();
    let (parts, _) = laid_out(|top| fixed + cff_index(&[vec![0; top]]).len(), parts);
    let body = parts
        .blocks
        .iter()
        .flat_map(|(_, data)| data.clone())
        .collect();
    [
        header,
        names,
        cff_index(&[parts.top]),
        strings,
        global,
        body,
    ]
    .concat()
}

/// A CFF2 table: the header, the Top DICT, an empty Global Subr INDEX, then the blocks.
pub(super) fn cff2_table(parts: impl Fn(&Layout) -> Parts) -> Vec<u8> {
    let global = cff2_index(&[]);
    let (parts, _) = laid_out(|top| 5 + top + global.len(), parts);
    let mut table = vec![2, 0, 5];
    table.extend((parts.top.len() as u16).to_be_bytes());
    let body = parts
        .blocks
        .iter()
        .flat_map(|(_, data)| data.clone())
        .collect();
    [table, parts.top, global, body].concat()
}

/// An OpenType font around a CFF or CFF2 table with `glyphs` glyphs.
pub(super) fn otf(table_tag: &[u8; 4], table: Vec<u8>, glyphs: u16) -> Vec<u8> {
    let mut hmtx = vec![0x03, 0xE8, 0, 0];
    hmtx.extend(vec![0; 2 * (usize::from(glyphs) - 1)]);
    let mut maxp = vec![0, 0, 0x50, 0];
    maxp.extend(glyphs.to_be_bytes());
    sfnt(&[
        (table_tag, table),
        (b"head", head_table()),
        (b"hhea", hhea_table()),
        (b"hmtx", hmtx),
        (b"maxp", maxp),
    ])
}

/// `glyph_count` glyphs: glyph 0 is `outer` references to glyph 1, which is `inner` references to
/// glyph 0xFFFF, which does not exist; glyph 2 is a triangle.
pub(super) fn missing_components_font(outer: usize, inner: usize) -> Vec<u8> {
    fn composite(target: u16, count: usize) -> Vec<u8> {
        let mut glyph = Vec::new();
        glyph.extend(be16(-1));
        for value in [0, 0, 1000, 700] {
            glyph.extend(be16(value));
        }
        for index in 0..count {
            let more = if index + 1 < count { 0x0020 } else { 0 };
            glyph.extend((0x0003_u16 | more).to_be_bytes());
            glyph.extend(target.to_be_bytes());
            glyph.extend([0; 4]);
        }
        glyph
    }
    let mut triangle = Vec::new();
    triangle.extend(be16(1));
    for value in [0, 0, 1000, 700] {
        triangle.extend(be16(value));
    }
    triangle.extend(be16(2));
    triangle.extend(be16(0));
    triangle.extend([1, 1, 1, 0]);
    for value in [0, 500, 500, 0, 700, -1400] {
        triangle.extend(be16(value));
    }
    let glyphs = [composite(1, outer), composite(0xFFFF, inner), triangle];
    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for glyph in &glyphs {
        loca.extend((glyf.len() as u32).to_be_bytes());
        glyf.extend(glyph);
        glyf.resize(glyf.len().next_multiple_of(4), 0);
    }
    loca.extend((glyf.len() as u32).to_be_bytes());
    let mut maxp = vec![0, 1, 0, 0];
    maxp.extend(3_u16.to_be_bytes());
    maxp.extend([0; 26]);
    let mut hmtx = Vec::new();
    hmtx.extend(1000_u16.to_be_bytes());
    hmtx.extend(be16(0));
    hmtx.extend(vec![0; 4]);
    sfnt(&[
        (b"glyf", glyf),
        (b"head", head_table()),
        (b"hhea", hhea_table()),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
    ])
}

/// The smallest VariationStore ttf-parser lets a CFF2 glyph run against: no axes, no regions, one
/// ItemVariationData with no region indexes.
pub(super) fn empty_variation_store() -> Vec<u8> {
    let mut store = Vec::new();
    store.extend(1_u16.to_be_bytes()); // format
    store.extend(12_u32.to_be_bytes()); // VariationRegionList offset
    store.extend(1_u16.to_be_bytes()); // itemVariationDataCount
    store.extend(16_u32.to_be_bytes()); // its offset
    store.extend([0, 0, 0, 0]); // axisCount, regionCount
    store.extend([0; 6]); // itemCount, wordDeltaCount, regionIndexCount
    [(store.len() as u16).to_be_bytes().to_vec(), store].concat()
}
