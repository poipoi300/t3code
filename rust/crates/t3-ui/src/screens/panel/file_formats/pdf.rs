//! PDF pages drawn to images with `hayro`, a rasterizer written in Rust. TypeScript drew them
//! with pdf.js in a worker (apps/web/src/components/files/PdfViewer.tsx).
//!
//! This runs only in the preview's helper process. A PDF's decoders and content streams cannot
//! be bounded from outside: a 2.6 MB file reached 3.5 GB while one page was drawn, a 3 KB file
//! of nested forms ran for 12 s and a 480 byte dash pattern allocates without end. The helper's
//! address-space limit and the host's kill are what bound them, so a host asks for a PDF only
//! where that limit is enforced (`isolate`); the limits here bound only what crosses back.

use std::sync::Arc;

use hayro::{
    PixmapSettings, RenderCache, RenderSettings,
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask, TransformExt,
        font::{Glyph, GlyphRun},
        hayro_cmap::BfString,
        interpret_page,
        kurbo::{BezPath, Rect, Shape},
    },
    hayro_syntax::Pdf,
    vello_cpu::color::palette::css::WHITE,
};

use super::pdf_page::{MAX_PAGE_TEXT, PageImage, PageSize, PageWords, PdfError};

/// TS: `MAX_PAGES`.
const MAX_PAGES: usize = 2000;
/// The width a page is drawn at, about twice a wide panel.
const TARGET_WIDTH: f32 = 1600.0;
/// The longest side of a drawn page.
const MAX_SIDE: f32 = 4096.0;
/// The most pixels of a drawn page, so that the image stays under the helper's reply bound even
/// when it does not compress at all.
const MAX_PIXELS: f32 = 4_000_000.0;

pub(super) struct Document(Pdf);

impl Document {
    pub(super) fn open(bytes: &[u8]) -> Result<Self, PdfError> {
        let pdf = Pdf::new(Arc::new(bytes.to_vec())).map_err(|error| match error {
            hayro::hayro_syntax::LoadPdfError::Decryption(_) => PdfError::Encrypted,
            hayro::hayro_syntax::LoadPdfError::Invalid => PdfError::Damaged,
        })?;
        match pdf.pages().len() {
            0 => Err(PdfError::Damaged),
            pages if pages > MAX_PAGES => Err(PdfError::TooManyPages),
            _ => Ok(Self(pdf)),
        }
    }

    pub(super) fn pages(&self) -> usize {
        self.0.pages().len()
    }

    /// One page on white, [`TARGET_WIDTH`] pixels wide unless its shape needs fewer.
    pub(super) fn render(&self, page: usize) -> Result<PageImage, PdfError> {
        let page = self.0.pages().get(page).ok_or(PdfError::Page)?;
        let (width, height) = page.render_dimensions();
        let size = PageSize::checked(width, height).ok_or(PdfError::Page)?;
        let scale = page_scale(width, height).ok_or(PdfError::Page)?;
        let pixmap = hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        );
        let (width, height) = (u32::from(pixmap.width()), u32::from(pixmap.height()));
        // Opaque white underneath: the alpha channel says nothing, so it is not sent.
        let rgb = pixmap
            .data_as_u8_slice()
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|&[red, green, blue, _]| [red, green, blue])
            .collect::<Vec<_>>();
        let mut encoded = Vec::new();
        let mut encoder = png::Encoder::new(&mut encoded, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder
            .write_header()
            .and_then(|mut writer| writer.write_image_data(&rgb))
            .map_err(|_| PdfError::Page)?;
        Ok(PageImage { size, png: encoded })
    }
}

impl Document {
    /// One page's text, for find (TS: pdf.js's text content): each glyph's character in the
    /// order drawn, a new line where the baseline moves and a space where a gap opens.
    pub(super) fn text(&self, page: usize) -> Result<PageWords, PdfError> {
        let page = self.0.pages().get(page).ok_or(PdfError::Page)?;
        let (width, height) = page.render_dimensions();
        let size = PageSize::checked(width, height).ok_or(PdfError::Page)?;
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut text = PageText::default();
        interpret_page(page, &mut context, &mut text);
        Ok(PageWords {
            size,
            text: text.out,
        })
    }
}

/// Collects a page's characters; nothing is drawn.
#[derive(Default)]
struct PageText {
    out: String,
    /// The length of `out` in UTF-16 units.
    units: usize,
    /// The last glyph's right edge, baseline and em, in page units.
    last: Option<(f64, f64, f64)>,
}

impl PageText {
    fn push(&mut self, text: &str) {
        for c in text.chars() {
            if self.units + c.len_utf16() > MAX_PAGE_TEXT {
                return;
            }
            self.units += c.len_utf16();
            self.out.push(c);
        }
    }
}

impl<'a> Device<'a> for PageText {
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        for glyph in run.glyphs() {
            // Page units: the run's transform after the glyph's own.
            let transform = props.transform * glyph.transform();
            let [a, b, c, d, x, y] = transform.as_coeffs();
            // Outlines are in units of 1/1000 em.
            let em = ((a * d - b * c).abs().sqrt() * 1000.0).max(f64::EPSILON);
            let right = match &**glyph {
                Glyph::Outline(outline) => {
                    let bounds = outline.outline().bounding_box();
                    if bounds.area() > 0.0 {
                        transform.transform_rect_bbox(bounds).x1
                    } else {
                        x
                    }
                }
                Glyph::Type3(_) => x + em / 2.0,
            };
            if let Some((last_right, last_y, last_em)) = self.last {
                let unit = em.max(last_em);
                let spaced = self.out.ends_with(char::is_whitespace) || self.out.is_empty();
                if (y - last_y).abs() > unit * 0.6 {
                    self.push("\n");
                } else if !spaced && x - last_right > unit * 0.2 {
                    self.push(" ");
                }
            }
            match glyph.as_unicode() {
                Some(BfString::Char(c)) => self.push(c.encode_utf8(&mut [0; 4])),
                Some(BfString::String(s)) => self.push(&s),
                None => {}
            }
            self.last = Some((right.max(x), y, em));
        }
    }
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

/// The scale that draws a `width` × `height` point page within the pixel bounds.
fn page_scale(width: f32, height: f32) -> Option<f32> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let scale = (TARGET_WIDTH / width)
        .min(MAX_SIDE / width)
        .min(MAX_SIDE / height)
        .min((MAX_PIXELS / (width * height)).sqrt());
    // The rasterizer needs at least one pixel each way.
    (width * scale >= 1.0 && height * scale >= 1.0).then_some(scale)
}

#[cfg(test)]
mod tests;
