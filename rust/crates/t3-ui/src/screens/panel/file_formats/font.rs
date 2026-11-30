use std::{collections::BTreeMap, sync::Arc};

use nsh_core::{
    SvgPaint,
    canvas::{FillRule, Num, Path, PathOp},
    prelude::*,
};
use ttf_parser::{Face, GlyphId, OutlineBuilder, Tag};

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

/// One outline command: what crosses from the helper process to the preview.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Op {
    Move(f32, f32),
    Line(f32, f32),
    Quad([f32; 4]),
    Cubic([f32; 6]),
    Close,
}

impl Op {
    fn path_op(self) -> PathOp {
        match self {
            Self::Move(x, y) => PathOp::MoveTo(Num::Const(x), Num::Const(y)),
            Self::Line(x, y) => PathOp::LineTo(Num::Const(x), Num::Const(y)),
            Self::Quad(values) => PathOp::QuadTo(values.map(Num::Const)),
            Self::Cubic(values) => PathOp::CubicTo(values.map(Num::Const)),
            Self::Close => PathOp::Close,
        }
    }
}

#[derive(Default)]
struct Outline(Vec<Op>);

impl Outline {
    fn push(&mut self, command: Op) {
        if self.0.len() <= GLYPH_COMMAND_LIMIT {
            self.0.push(command);
        }
    }
}

impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.push(Op::Move(x, y));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.push(Op::Line(x, y));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.push(Op::Quad([x1, y1, x, y]));
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.push(Op::Cubic([x1, y1, x2, y2, x, y]));
    }
    fn close(&mut self) {
        self.push(Op::Close);
    }
}

/// Why a font gives no specimen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Not a font, no outlines, or too much work to outline.
    Damaged = 0,
    /// The deadline passed, or the viewer closed.
    Stopped = 1,
    /// The font needs the helper process, which this host does not have.
    NeedsHelper = 2,
}

impl Refusal {
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn from_code(code: u8) -> Option<Self> {
        [Self::Damaged, Self::Stopped, Self::NeedsHelper]
            .into_iter()
            .find(|refusal| *refusal as u8 == code)
    }
}

/// Where a font is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// In the helper process, which is killed at the deadline. `precheck` refuses the fonts the
    /// work estimate recognises as bombs at once rather than at the deadline; the tests turn it
    /// off to show that the helper's kill is what bounds the work.
    Helper { precheck: bool },
    /// In the preview's own process, where nothing can interrupt ttf-parser. Only TrueType
    /// outlines, whose work estimate is a few lines over the table directory, are decoded.
    Inline,
}

/// Fonts the inline mode decodes are at most this large.
pub(super) const INLINE_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RawGlyph {
    pub advance: f32,
    pub ops: Vec<Op>,
}

/// A decoded font as plain data: the specimen's characters, advances and outline commands.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Raw {
    pub units_per_em: f32,
    pub glyphs: BTreeMap<char, RawGlyph>,
}

impl Raw {
    pub(super) fn decode(bytes: &[u8], stop: &Stop, mode: Mode) -> Result<Self, Refusal> {
        if mode == Mode::Inline && bytes.len() > INLINE_MAX_BYTES {
            return Err(Refusal::NeedsHelper);
        }
        let data = nsh_core::font_data(bytes).map_err(|_| Refusal::Damaged)?;
        let face = Face::parse(&data, 0).map_err(|_| Refusal::Damaged)?;
        let has = |tag: &[u8; 4]| face.raw_face().table(Tag::from_bytes(tag)).is_some();
        if mode == Mode::Inline && (has(b"CFF ") || has(b"CFF2") || data.len() > INLINE_MAX_BYTES) {
            return Err(Refusal::NeedsHelper);
        }
        let units_per_em = f32::from(face.units_per_em());
        let mut work = GlyphWork::new(&face);
        let mut glyphs = BTreeMap::new();
        for ch in SPECIMENS.iter().flat_map(|(sample, _)| sample.chars()) {
            if glyphs.contains_key(&ch) {
                continue;
            }
            if stop.is_set() {
                return Err(Refusal::Stopped);
            }
            let id = face.glyph_index(ch).unwrap_or(GlyphId(0));
            if mode != (Mode::Helper { precheck: false }) && work.of(id) > work.limit() {
                return Err(Refusal::Damaged);
            }
            let mut outline = Outline::default();
            face.outline_glyph(id, &mut outline);
            if outline.0.len() > GLYPH_COMMAND_LIMIT {
                return Err(Refusal::Damaged);
            }
            glyphs.insert(
                ch,
                RawGlyph {
                    ops: outline.0,
                    advance: face
                        .glyph_hor_advance(id)
                        .map_or(units_per_em / 2.0, f32::from),
                },
            );
        }
        glyphs
            .values()
            .any(|glyph| !glyph.ops.is_empty())
            .then_some(Self {
                units_per_em,
                glyphs,
            })
            .ok_or(Refusal::Damaged)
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

impl From<Raw> for FontSpecimen {
    fn from(raw: Raw) -> Self {
        Self {
            units_per_em: raw.units_per_em,
            glyphs: raw
                .glyphs
                .into_iter()
                .map(|(ch, glyph)| {
                    let ops = glyph.ops.into_iter().map(Op::path_op).collect::<Vec<_>>();
                    (
                        ch,
                        Glyph {
                            outline: ops.into(),
                            advance: glyph.advance,
                        },
                    )
                })
                .collect(),
        }
    }
}

impl FontSpecimen {
    /// Decodes in this process, with the work estimate in front. The preview itself decodes in
    /// the helper (`Raw::decode` with [`Mode::Helper`]); this is what tests build fonts with.
    #[cfg(test)]
    pub(super) fn decode(bytes: &[u8], stop: &Stop) -> Option<Self> {
        Raw::decode(bytes, stop, Mode::Helper { precheck: true })
            .ok()
            .map(Self::from)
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
        super::{
            font_fixtures::*,
            font_work::{CFF_LIMIT, GLYF_LIMIT},
        },
        *,
    };

    /// Turns a hang into a failure. A bounded decode takes milliseconds.
    const HANG_GUARD: Duration = Duration::from_secs(30);

    fn forever() -> Arc<Stop> {
        Stop::after(Duration::from_secs(3600))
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
