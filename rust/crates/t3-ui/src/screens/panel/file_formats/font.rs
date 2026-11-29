use std::{collections::BTreeMap, sync::Arc};

use nsh_core::{
    SvgPaint,
    canvas::{FillRule, Num, Path, PathOp},
    prelude::*,
};
use ttf_parser::{Face, OutlineBuilder};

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
    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let data = nsh_core::font_data(bytes).ok()?;
        let face = Face::parse(&data, 0).ok()?;
        let units_per_em = f32::from(face.units_per_em());
        let mut glyphs = BTreeMap::new();
        for ch in SPECIMENS.iter().flat_map(|(sample, _)| sample.chars()) {
            if glyphs.contains_key(&ch) {
                continue;
            }
            let id = face.glyph_index(ch).unwrap_or(ttf_parser::GlyphId(0));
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
