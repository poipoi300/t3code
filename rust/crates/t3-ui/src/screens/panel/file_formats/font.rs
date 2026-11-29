use std::{collections::BTreeMap, sync::Arc};

use nsh_core::{
    SvgPaint,
    canvas::{FillRule, Num, Path, PathOp},
    prelude::*,
};
use ttf_parser::{Face, GlyphId, OutlineBuilder};

use super::{font_work::GlyphWork, stop::Stop};
use crate::{i18n::t, theme::tw};

const GLYPH_COMMAND_LIMIT: usize = 4_096;
const SPECIMENS: [(&str, f32); 8] = [
    ("ABCDEFGHIJKLMNOPQRSTUVWXYZ", 24.0),
    ("abcdefghijklmnopqrstuvwxyz", 24.0),
    ("0123456789 !?&@#%(){}[]", 24.0),
    ("The quick brown fox jumps over the lazy dog.", 12.0),
    ("The quick brown fox jumps over the lazy dog.", 16.0),
    ("The quick brown fox jumps over the lazy dog.", 24.0),
    ("The quick brown fox jumps over the lazy dog.", 40.0),
    ("The quick brown fox jumps over the lazy dog.", 64.0),
];

#[derive(Default)]
struct Outline(Vec<PathOp>);

impl Outline {
    fn push(&mut self, command: PathOp) {
        if self.0.len() <= GLYPH_COMMAND_LIMIT {
            self.0.push(command);
        }
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.push(PathOp::MoveTo(Num::Const(x), Num::Const(y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.push(PathOp::LineTo(Num::Const(x), Num::Const(y)));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.push(PathOp::QuadTo([x1, y1, x, y].map(Num::Const)));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.push(PathOp::CubicTo([x1, y1, x2, y2, x, y].map(Num::Const)));
    }
    fn close(&mut self) {
        self.push(PathOp::Close);
    }
}

struct Glyph {
    outline: Path,
    advance: f32,
}

pub struct FontSpecimen {
    units_per_em: f32,
    glyphs: BTreeMap<char, Glyph>,
}

impl FontSpecimen {
    pub(super) fn decode(bytes: &[u8], stop: &Stop) -> Option<Self> {
        let data = nsh_core::font_data(bytes).ok()?;
        let face = Face::parse(&data, 0).ok()?;
        let units_per_em = f32::from(face.units_per_em());
        let mut work = GlyphWork::new(&face);
        let mut glyphs = BTreeMap::new();
        for ch in SPECIMENS.iter().flat_map(|(sample, _)| sample.chars()) {
            if glyphs.contains_key(&ch) {
                continue;
            }
            if stop.is_set() {
                return None;
            }
            let id = face.glyph_index(ch).unwrap_or(GlyphId(0));
            if work.of(id) > work.limit() {
                return None;
            }
            let mut outline = Outline::default();
            face.outline_glyph(id, &mut outline);
            if outline.0.len() > GLYPH_COMMAND_LIMIT {
                return None;
            }
            glyphs.insert(
                ch,
                Glyph {
                    outline: outline.0.into(),
                    advance: face
                        .glyph_hor_advance(id)
                        .map_or(units_per_em / 2.0, f32::from),
                },
            );
        }
        glyphs
            .values()
            .any(|glyph| !glyph.outline.is_empty())
            .then_some(Self {
                units_per_em,
                glyphs,
            })
    }

    pub(super) fn view(self: Arc<Self>) -> impl IntoElement {
        let rows = SPECIMENS
            .into_iter()
            .enumerate()
            .map(move |(index, (sample, size))| {
                let scale = size / self.units_per_em;
                let mut drawing = Painter::new().fill_style_from_view(SvgPaint::CurrentColor);
                let mut x = 2.0_f32;
                for ch in sample.chars() {
                    let glyph = &self.glyphs[&ch];
                    if !glyph.outline.is_empty() {
                        drawing = drawing
                            .save()
                            .translate(x, size * 1.15)
                            .scale(scale, -scale)
                            .fill_path(&glyph.outline, FillRule::NonZero)
                            .restore();
                    }
                    x += glyph.advance * scale;
                }
                let rendered = canvas(drawing)
                    .label(sample)
                    .w(px(x.min(8_192.0) + 8.0))
                    .h(px(size * 1.55))
                    .app_class(tw("shrink-0 text-foreground"));
                view()
                    .app_class(tw("flex shrink-0 flex-col"))
                    .child((index >= 3).then(|| {
                        text(format!("{size} px"))
                            .app_class(tw("font-mono text-xs text-muted-foreground"))
                    }))
                    .child(scroll().horizontal().child(rendered))
            });
        scroll().app_class(tw("min-h-0 flex-1")).child(
            view()
                .app_class(tw("flex flex-col gap-3 px-6 py-5"))
                .child(text(t("Font preview")).app_class(tw("text-lg font-medium")))
                .children(rows),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread, time::Duration};

    use super::{
        super::font_work::{CFF_LIMIT, GLYF_LIMIT},
        *,
    };

    /// Turns a hang into a failure. A bounded decode takes milliseconds.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    fn forever() -> Arc<Stop> {
        Stop::after(Duration::from_secs(3600))
    }

    fn be16(value: i16) -> [u8; 2] {
        value.to_be_bytes()
    }

    fn sfnt(tables: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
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

    fn head_table() -> Vec<u8> {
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

    fn hhea_table() -> Vec<u8> {
        let mut hhea = vec![0, 1, 0, 0];
        hhea.extend(be16(800));
        hhea.extend(be16(-200));
        hhea.extend([0; 26]);
        hhea.extend(1_u16.to_be_bytes());
        hhea
    }

    fn cff_index(items: &[Vec<u8>]) -> Vec<u8> {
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
    fn int(value: i32) -> u8 {
        u8::try_from(value + 139).expect("a one byte operand")
    }

    /// One CFF glyph that calls local subroutine 0, which calls subroutine 1 `fanout` times, and
    /// so on for `depth` subroutines, the last drawing a line. `cycle` makes the last call 0.
    /// Each subroutine is under 300 bytes: this font is `fanout^depth` tokens.
    fn cff_font(fanout: usize, depth: usize, cycle: bool) -> Vec<u8> {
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
    fn cff_with(glyph: Vec<u8>, subroutines: &[Vec<u8>]) -> Vec<u8> {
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
    fn composite_font(fanout: usize, depth: usize, cycle: bool) -> Vec<u8> {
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

    fn decoded(bytes: Vec<u8>) -> Option<FontSpecimen> {
        let (done, result) = mpsc::channel();
        thread::spawn(move || done.send(FontSpecimen::decode(&bytes, &forever())));
        result
            .recv_timeout(HANG_GUARD)
            .expect("decoding never finished")
    }

    #[test]
    fn a_small_composite_font_draws() {
        let font = decoded(composite_font(4, 2, false)).expect("a composite of triangles");
        assert!(font.glyphs.values().all(|glyph| !glyph.outline.is_empty()));
    }

    #[test]
    fn a_composite_that_expands_past_the_work_limit_is_refused() {
        // 1,000^3 triangles from 18 KB: ttf-parser would call back a billion times.
        assert!(decoded(composite_font(1000, 3, false)).is_none());
    }

    #[test]
    fn a_composite_weighs_every_reuse_of_its_components() {
        let bytes = composite_font(10, 3, false);
        let face = Face::parse(&bytes, 0).expect("font");
        let mut work = GlyphWork::new(&face);
        // A triangle is 3 points and 1 contour; each composite adds 1 to its 10 components.
        assert_eq!(work.of(GlyphId(3)), 4);
        assert_eq!(work.of(GlyphId(2)), 41);
        assert_eq!(work.of(GlyphId(1)), 411);
        assert_eq!(work.of(GlyphId(0)), 4_111);
    }

    #[test]
    fn a_composite_just_past_the_work_limit_is_refused_before_it_is_drawn() {
        let bytes = composite_font(GLYF_LIMIT as usize / 4 + 1, 1, false);
        let face = Face::parse(&bytes, 0).expect("font");
        assert!(GlyphWork::new(&face).of(GlyphId(0)) > GLYF_LIMIT);
        assert!(decoded(bytes).is_none());
    }

    #[test]
    fn a_composite_that_contains_itself_is_refused() {
        assert!(decoded(composite_font(2, 3, true)).is_none());
    }

    #[test]
    fn a_small_cff_font_draws() {
        let font = decoded(cff_font(4, 3, false)).expect("subroutines that draw lines");
        assert!(font.glyphs.values().all(|glyph| !glyph.outline.is_empty()));
    }

    #[test]
    fn a_cff_subroutine_bomb_is_refused() {
        // 2 KB: 100^8 line segments. ttf-parser limits nesting to 10, not fan-out.
        assert!(decoded(cff_font(100, 9, false)).is_none());
    }

    #[test]
    fn a_cff_subroutine_may_use_operands_its_caller_pushed() {
        // Subroutine 0 calls the subroutine number the glyph left on the stack.
        let subroutines = [vec![10, 11], vec![int(10), int(10), 5, 11]];
        let glyph = vec![int(0), int(0), 21, int(1 - 107), int(-107), 10, 14];
        assert!(decoded(cff_with(glyph, &subroutines)).is_some());
    }

    #[test]
    fn a_cff_subroutine_that_calls_itself_is_refused() {
        assert!(decoded(cff_font(2, 3, true)).is_none());
    }

    #[test]
    fn a_cff_glyph_weighs_every_call() {
        let bytes = cff_font(10, 3, false);
        let face = Face::parse(&bytes, 0).expect("font");
        let mut work = GlyphWork::new(&face);
        // Subroutine 2 is 3 operands and a return; each level above makes 10 two-token calls,
        // returns, and adds what it called ten times. The glyph is 6 tokens and one call.
        assert_eq!(work.of(GlyphId(0)), 6 + (1 + 10 * (2 + (1 + 10 * (2 + 4)))));
        assert_eq!(work.limit(), CFF_LIMIT);
    }

    #[test]
    fn a_stopped_decode_returns_nothing() {
        let stop = forever();
        stop.cancel();
        assert!(FontSpecimen::decode(&composite_font(2, 2, false), &stop).is_none());
        assert!(FontSpecimen::decode(&composite_font(2, 2, false), &forever()).is_some());
        assert!(
            FontSpecimen::decode(&composite_font(2, 2, false), &Stop::after(Duration::ZERO))
                .is_none()
        );
    }
}
