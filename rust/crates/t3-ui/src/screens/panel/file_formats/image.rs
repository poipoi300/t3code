//! Port of PreviewImageContent.tsx using NSH's image and scroll primitives.

use nsh_core::{
    platform::clipboard::{image_mime, image_size},
    prelude::*,
};
use t3_client::workspace::project_files::assets::{AssetReadError, preview_data_url};

use super::{asset_failure, asset_preview};
use crate::{
    i18n::t,
    screens::panel::file_viewer::{PreviewAsset, file_surface_button, file_surface_toggle},
    theme::tw,
    ui::icon::Icon,
};

const IMAGE_MAX_BYTES: usize = 12 * 1024 * 1024;
// A decoder may expand 16-bit color plus alpha to eight bytes per pixel.
const MAX_BYTES_PER_PIXEL: u64 = 8;
const MAX_DECODED_BYTES: u64 = 128_000_000;
const MAX_SIDE: u32 = 16_384;
const PADDING: f32 = 32.0;
const MIN_SCALE: f32 = 0.05;
const MAX_SCALE: f32 = 8.0;

/// Validate the actual raster and bound the dimensions before handing bytes to the platform.
pub(crate) fn raster_info(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    let mime = image_mime(bytes)?;
    let static_raster = match mime {
        "image/png" => static_png(bytes),
        "image/jpeg" | "image/bmp" => true,
        "image/webp" => simple_webp(bytes),
        // The size of a GIF frame can exceed the logical screen from its header.
        _ => false,
    };
    let (width, height) = image_size(bytes)?;
    (static_raster && bounded_size(width, height)).then_some((mime, width, height))
}

/// TS `readMediaPng`'s refusals, for an image Copy image cannot put on the clipboard.
pub(crate) const COPY_UNDECODABLE: &str =
    "This image could not be decoded for copying. Try saving it instead.";
pub(crate) const COPY_TOO_LARGE: &str =
    "This image is too large or has no usable dimensions. Try saving it instead.";

/// TS `readMediaPng` for the native clipboard: `bytes` as a PNG of at most `max_png` bytes. A
/// bounded still PNG ([`raster_info`]) is kept as it is; a bounded JPEG is decoded, never past the
/// size its header gave, and encoded as PNG. Anything else (SVG, GIF, an animated or oversized
/// raster, bytes that only claim to be an image) is refused before any platform decoder sees it.
pub(crate) fn clipboard_png(bytes: &[u8], max_png: usize) -> Result<Vec<u8>, &'static str> {
    let Some((mime, width, height)) = raster_info(bytes) else {
        let oversized = image_mime(bytes).is_some()
            && image_size(bytes).is_some_and(|(width, height)| !bounded_size(width, height));
        return Err(if oversized {
            COPY_TOO_LARGE
        } else {
            COPY_UNDECODABLE
        });
    };
    let png = match mime {
        "image/png" => bytes.to_vec(),
        "image/jpeg" => jpeg_png(bytes, width, height).ok_or(COPY_UNDECODABLE)?,
        _ => return Err(COPY_UNDECODABLE),
    };
    if png.len() > max_png {
        return Err(COPY_TOO_LARGE);
    }
    Ok(png)
}

/// A JPEG of `width` × `height` (its checked header) as an RGB PNG.
fn jpeg_png(jpeg: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    use zune_jpeg::zune_core::{
        bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions,
    };
    let options = DecoderOptions::default()
        .set_max_width(width as usize)
        .set_max_height(height as usize)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut decoder = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    if (u32::from(info.width), u32::from(info.height)) != (width, height)
        || pixels.len() != width as usize * height as usize * 3
    {
        return None;
    }
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&pixels))
        .ok()?;
    Some(out)
}

pub(crate) fn bounded_size(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= MAX_SIDE
        && height <= MAX_SIDE
        && u64::from(width) * u64::from(height) * MAX_BYTES_PER_PIXEL <= MAX_DECODED_BYTES
}

// Simple WebP holds exactly one bounded bitstream and no extended canvas or metadata chunks.
fn simple_webp(bytes: &[u8]) -> bool {
    let Some([a, b, c, d]) = bytes.get(4..8) else {
        return false;
    };
    let riff_len = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
    let Some([b'V', b'P', b'8', b' ' | b'L', a, b, c, d]) = bytes.get(12..20) else {
        return false;
    };
    let chunk_len = u32::from_le_bytes([*a, *b, *c, *d]) as usize;
    riff_len == bytes.len() - 8 && chunk_len.checked_add(chunk_len % 2) == Some(bytes.len() - 20)
}

fn static_png(bytes: &[u8]) -> bool {
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR") {
        return false;
    }
    // Skip the validated IHDR envelope and check each remaining chunk's full extent.
    let Some(mut chunks) = bytes.get(33..) else {
        return false;
    };
    let mut has_data = false;
    while let Some([a, b, c, d, kind @ ..]) = chunks.get(..8) {
        let len = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
        let Some(next) = len.checked_add(12).and_then(|end| chunks.get(end..)) else {
            return false;
        };
        match kind {
            b"acTL" | b"IHDR" => return false,
            b"IDAT" => has_data = true,
            b"IEND" => return has_data && len == 0 && next.is_empty(),
            _ => {}
        }
        chunks = next;
    }
    false
}

/// `actions` is the media menu of a workspace image (`FilePreviewPanel`'s `actionsSource`); it
/// covers the image and its failure message alike.
pub(crate) fn image_preview(
    asset: PreviewAsset,
    name: String,
    actions: Option<t3_client::preview::media_actions::MediaSource>,
) -> AnyElement {
    let environment = asset.environment.clone();
    let preview = asset_preview(asset, IMAGE_MAX_BYTES, move |result| match result {
        Err(AssetReadError::TooLarge) => {
            asset_failure(t("Preview limited to files under 12 MB.")).into_element()
        }
        Err(AssetReadError::Unavailable) => {
            asset_failure(t("Unable to load workspace image.")).into_element()
        }
        Ok(bytes) => match raster_info(&bytes) {
            Some((mime, width, height)) => {
                preview_image_content(preview_data_url(mime, &bytes), &name, (width, height))
                    .into_element()
            }
            None => asset_failure(t("Unable to load image.")).into_element(),
        },
    });
    match actions {
        Some(source) => crate::screens::preview::media::media_actions_filling(
            source,
            crate::screens::preview::media::media_host(Some(&environment)),
            preview,
        )
        .into_element(),
        None => preview.into_element(),
    }
}

pub(super) fn preview_image_content(
    source: String,
    name: &str,
    (width, height): (u32, u32),
) -> impl IntoElement {
    let name = SharedString::from(name.to_owned());
    let natural = signal((width, height));
    let viewport = signal(None::<(f32, f32)>);
    let zoom = signal(None::<f32>);
    let failed = signal(false);
    let fit = computed(move || {
        viewport.get().map_or(1.0, |(vw, vh)| {
            let (width, height) = natural.get();
            1.0_f32
                .min((vw - PADDING).max(1.0) / width as f32)
                .min((vh - PADDING).max(1.0) / height as f32)
        })
    });
    let scale = computed(move || zoom.get().unwrap_or_else(|| fit.get()));
    let change = move |factor: f32| {
        zoom.set(Some(
            (scale.get_untracked() * factor).clamp(MIN_SCALE, MAX_SCALE),
        ))
    };
    let content_w = move || {
        px(viewport
            .get()
            .map_or(0.0, |(w, _)| w)
            .max(natural.get().0 as f32 * scale.get() + PADDING))
    };
    let content_h = move || {
        px(viewport
            .get()
            .map_or(0.0, |(_, h)| h)
            .max(natural.get().1 as f32 * scale.get() + PADDING))
    };
    view()
        .app_class(tw("flex min-h-0 flex-1 flex-col"))
        .child(when(move || failed.get(), || asset_failure(t("Unable to load image."))))
        .child(
            view()
                .app_class(move || Some(tw(if failed.get() { "hidden" } else { "flex min-h-0 flex-1 flex-col" })))
                .child(
                    view()
                        .app_class(tw("flex min-h-10 shrink-0 flex-wrap items-center justify-between gap-2 border-b border-border/60 px-3 py-1 text-xs text-muted-foreground"))
                        .child(text(move || {
                            let (width, height) = natural.get();
                            let formats = crate::i18n::formats();
                            format!("{} × {}", formats.decimal(f64::from(width)), formats.decimal(f64::from(height)))
                        }).app_class(tw("tabular-nums")))
                        .child(
                            view()
                                .app_class(tw("flex items-center gap-1"))
                                .child(file_surface_button(t("Zoom out"), Icon::Minus, move || scale.get() <= MIN_SCALE, move || change(1.0 / 1.25)))
                                .child(text(move || format!("{}%", (scale.get() * 100.0).round())).app_class(tw("min-w-10 text-center tabular-nums")))
                                .child(file_surface_button(t("Zoom in"), Icon::Plus, move || scale.get() >= MAX_SCALE, move || change(1.25)))
                                .child(file_surface_toggle(computed(move || zoom.get().is_none()), |_| t("Fit image"), |_| Icon::Scan, move || zoom.set(None)))
                                .child(file_surface_toggle(computed(move || zoom.get() == Some(1.0)), |_| t("Actual image size"), |_| Icon::Maximize, move || zoom.set(Some(1.0)))),
                        ),
                )
                .child(
                    // NSH scrolls along one axis per native view. Keep the vertical viewport at
                    // the available height and let its child extend in both directions.
                    scroll()
                        .horizontal()
                        .app_class(tw("min-h-0 flex-1"))
                        .on_layout(move |bounds: &Bounds<Points>| viewport.set(Some((bounds.size.width.0, bounds.size.height.0))))
                        .child(
                            scroll()
                                .w(content_w)
                                .h(move || px(viewport.get().map_or(0.0, |(_, h)| h)))
                                .child(
                                    view()
                                        .app_class(tw("flex shrink-0 items-center justify-center p-4"))
                                        .h(content_h)
                                        .child(
                                            image(source)
                                                .role(AccessibilityRole::Image)
                                                .label(name)
                                                .app_class(tw("shrink-0"))
                                                .w(move || px(natural.get().0 as f32 * scale.get()))
                                                .h(move || px(natural.get().1 as f32 * scale.get()))
                                                .on_load(move |size: &Size<DevicePixels>| {
                                                    let width = size.width.0.unsigned_abs();
                                                    let height = size.height.0.unsigned_abs();
                                                    if bounded_size(width, height) {
                                                        natural.set((width, height));
                                                    } else {
                                                        failed.set(true);
                                                    }
                                                })
                                                .on_error(move |_: &str| failed.set(true)),
                                        ),
                                ),
                        ),
                ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png() -> Vec<u8> {
        nsh_core::image::decode_data_uri(
            "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==",
        )
        .expect("PNG fixture")
        .1
    }

    #[test]
    fn a_copied_image_is_a_bounded_png_and_nothing_else_reaches_the_clipboard() {
        // A still PNG is kept byte for byte.
        let png = png();
        assert_eq!(clipboard_png(&png, 1 << 20), Ok(png.clone()));
        // A JPEG becomes a PNG of its own size.
        let jpeg: &[u8] = include_bytes!("../../../../tests/ui/prv_2.jpg");
        let (_, width, height) = raster_info(jpeg).expect("fixture");
        let converted = clipboard_png(jpeg, usize::MAX).expect("converted");
        let reader = png::Decoder::new(converted.as_slice())
            .read_info()
            .expect("a PNG");
        assert_eq!((reader.info().width, reader.info().height), (width, height));
        // Over the PNG bound once encoded.
        assert_eq!(clipboard_png(&png, png.len() - 1), Err(COPY_TOO_LARGE));
        // A header claiming far more pixels than any preview draws.
        let mut bomb = png.clone();
        bomb[16..20].copy_from_slice(&65_535_u32.to_be_bytes());
        bomb[20..24].copy_from_slice(&65_535_u32.to_be_bytes());
        assert_eq!(clipboard_png(&bomb, usize::MAX), Err(COPY_TOO_LARGE));
        // Not a raster, or a raster the clipboard path does not take.
        let svg = br#"<svg xmlns="http://www.w3.org/2000/svg" onload="alert(1)"/>"#;
        assert_eq!(clipboard_png(svg, usize::MAX), Err(COPY_UNDECODABLE));
        assert_eq!(
            clipboard_png(b"GIF89a\x01\0\x01\0", usize::MAX),
            Err(COPY_UNDECODABLE)
        );
        assert_eq!(clipboard_png(b"corrupt", usize::MAX), Err(COPY_UNDECODABLE));
        assert_eq!(clipboard_png(&png[..41], usize::MAX), Err(COPY_UNDECODABLE));
    }

    #[test]
    fn raster_dimensions_are_bounded_for_wide_samples() {
        assert!(bounded_size(4_000, 4_000));
        assert!(!bounded_size(4_001, 4_000));
        assert!(!bounded_size(0, 1));
        assert!(!bounded_size(1, 16_385));
        let mut oversized = png();
        oversized[16..20].copy_from_slice(&4_001_u32.to_be_bytes());
        oversized[20..24].copy_from_slice(&4_000_u32.to_be_bytes());
        assert!(raster_info(&oversized).is_none());
    }

    #[test]
    fn raster_preflight_rejects_malformed_and_animated_inputs() {
        let png = png();
        assert_eq!(raster_info(&png), Some(("image/png", 1, 1)));

        let mut first_chunk = png.clone();
        first_chunk[12..16].copy_from_slice(b"tEXt");
        assert!(raster_info(&first_chunk).is_none(), "IHDR must be first");
        assert!(raster_info(&png[..41]).is_none(), "IDAT is truncated");

        let animated = [
            &png[..33],
            b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0\0\0\0\0",
            &png[33..],
        ]
        .concat();
        assert!(raster_info(&animated).is_none());
        assert!(raster_info(b"RIFF\x16\0\0\0WEBPVP8X\x0a\0\0\0\0\0\0\0\0\0\0\0\0\0").is_none());
        assert!(raster_info(b"GIF89a\x01\0\x01\0").is_none());
        assert!(raster_info(b"corrupt").is_none());
    }
}
