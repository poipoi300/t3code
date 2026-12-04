//! Stash images use the same data URLs and platform storage as composer drafts.
use super::{attachment_intake::serialize_composer_images, web_content};
use crate::platform::{Platform, StorageArea, StorageKey, StorageWrite};
use crate::view_logic::shell::stash::{Entry, SavedImage, partition_attachments};
use base64::{Engine, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageDecoder, ImageReader, imageops::FilterType};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Cursor, mem};
use t3_contracts::chat_attachment::PROVIDER_SEND_TURN_MAX_ATTACHMENTS;

const MAX_IMAGE_CHARS: usize = 1_300_000;
const MAX_EDGE: f64 = 2_000.0;
const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
const WEBP: &str = "image/webp";

// The tuple identifies an ordinary storage row. Neither the attachment id nor its name
// is interpreted as a host path, including when an entry is restored, deleted, or evicted.
fn image_key(entry_id: &str, image_id: &str) -> StorageKey {
    StorageKey::new(
        "prompt-stash-images",
        None,
        json!([entry_id, image_id]).to_string(),
    )
}

pub(super) async fn prepare(
    platform: &dyn Platform,
    entry: &mut Entry,
    images: &[Value],
    cached: &[Value],
) -> Vec<StorageWrite> {
    let mut candidates = Vec::new();
    let mut oversized = Vec::new();
    let mut unreadable = Vec::new();
    for original in images {
        let name = original["name"].as_str().unwrap_or("Image");
        let saved = serialize_composer_images(platform, std::slice::from_ref(original), cached)
            .await
            .pop()
            .and_then(|value| serde_json::from_value::<SavedImage>(value).ok());
        let Some(mut image) = saved else {
            unreadable.push(name.into());
            continue;
        };
        match fit_to_budget(platform, &mut image).await {
            Ok(()) => candidates.push(image),
            Err(ImageFailure::TooLarge) => oversized.push(name.into()),
            Err(ImageFailure::Unreadable) => unreadable.push(name.into()),
        }
    }
    let (mut kept, overflow) = partition_attachments(candidates);
    oversized.extend(overflow);
    entry.dropped_image_names = oversized;
    entry.unreadable_image_names = Some(unreadable);
    let writes = kept
        .iter_mut()
        .map(|image| StorageWrite {
            key: image_key(&entry.id, &image.id),
            value: Some(mem::take(&mut image.data_url).into_bytes()),
        })
        .collect();
    entry.attachments = kept;
    writes
}

pub(super) fn removals(entry: &Entry) -> impl Iterator<Item = StorageWrite> + '_ {
    entry
        .attachments
        .iter()
        .filter(|image| image.data_url.is_empty())
        .map(|image| StorageWrite {
            key: image_key(&entry.id, &image.id),
            value: None,
        })
}

pub(super) async fn load(
    platform: &dyn Platform,
    entry: &Entry,
) -> Result<Vec<Option<Value>>, crate::ClientError> {
    let mut images = Vec::with_capacity(entry.attachments.len());
    for image in &entry.attachments {
        let stored;
        let data = if image.data_url.is_empty() {
            stored = platform
                .get(StorageArea::Ordinary, image_key(&entry.id, &image.id))
                .await?;
            stored
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .unwrap_or_default()
        } else {
            &image.data_url
        };
        // Inline data URLs from earlier versions still hydrate through the same draft format.
        let hydrated = if data.len() <= MAX_IMAGE_CHARS && decode_data_url(data).is_some() {
            let mut draft_image = serde_json::to_value(image)?;
            draft_image["type"] = json!("image");
            draft_image["file"] = json!("memory");
            draft_image["previewUrl"] = json!(data);
            draft_image["dataUrl"] = json!(data);
            Some(draft_image)
        } else {
            None
        };
        images.push(hydrated);
    }
    Ok(images)
}

#[derive(Default)]
pub(super) struct RestoreImages {
    pub missing: Vec<String>,
    pub overflow: Vec<String>,
}

pub(super) fn restore(
    document: &mut Value,
    key: &str,
    entry: &Entry,
    loaded: Vec<Option<Value>>,
    reserved: usize,
) -> RestoreImages {
    let mut report = RestoreImages::default();
    let draft = &document["draftsByThreadKey"][key];
    let existing = draft["images"].as_array().map_or(&[][..], Vec::as_slice);
    let ids: BTreeSet<_> = existing
        .iter()
        .filter_map(|image| image["id"].as_str())
        .collect();
    let keys: BTreeSet<_> = existing.iter().map(web_content::dedup_key).collect();
    let files = draft["files"].as_array().map_or(0, Vec::len);
    let capacity =
        PROVIDER_SEND_TURN_MAX_ATTACHMENTS.saturating_sub(existing.len() + files + reserved);
    let mut pending = Vec::new();
    for (image, hydrated) in entry.attachments.iter().zip(loaded) {
        let Some(hydrated) = hydrated else {
            report.missing.push(image.name.clone());
            continue;
        };
        if ids.contains(image.id.as_str()) || keys.contains(&web_content::dedup_key(&hydrated)) {
            continue;
        }
        if pending.len() == capacity {
            report.overflow.push(image.name.clone());
            continue;
        }
        pending.push(hydrated);
    }
    web_content::add_images(document, key, &pending, false);
    report
}

fn decode_data_url(data: &str) -> Option<Vec<u8>> {
    let (header, payload) = data.strip_prefix("data:")?.split_once(',')?;
    if header.ends_with(";base64") {
        STANDARD.decode(payload).ok().or_else(|| {
            let payload: String = payload
                .chars()
                .filter(|ch| !ch.is_ascii_whitespace())
                .collect();
            STANDARD
                .decode(&payload)
                .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&payload))
                .ok()
        })
    } else {
        percent_encoding::percent_decode_str(payload)
            .decode_utf8()
            .ok()
            .map(|text| text.as_bytes().to_vec())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ImageFailure {
    TooLarge,
    Unreadable,
}

async fn fit_to_budget(
    platform: &dyn Platform,
    image: &mut SavedImage,
) -> Result<(), ImageFailure> {
    if image.data_url.len() <= MAX_IMAGE_CHARS {
        return decode_data_url(&image.data_url)
            .map(|_| ())
            .ok_or(ImageFailure::Unreadable);
    }
    let bytes = decode_data_url(&image.data_url).ok_or(ImageFailure::Unreadable)?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| ImageFailure::Unreadable)?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits.clone());
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| ImageFailure::Unreadable)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(|_| ImageFailure::TooLarge)?;
    decoder
        .set_limits(limits)
        .map_err(|_| ImageFailure::Unreadable)?;
    let orientation = decoder
        .orientation()
        .map_err(|_| ImageFailure::Unreadable)?;
    let mut bitmap = DynamicImage::from_decoder(decoder).map_err(|_| ImageFailure::Unreadable)?;
    bitmap.apply_orientation(orientation);
    let longest = f64::from(bitmap.width().max(bitmap.height()));
    for scale in [1.0, 0.75, 0.55] {
        platform.yield_to_host().await;
        let factor = ((longest.min(MAX_EDGE) * scale).round() / longest).min(1.0);
        let width = (f64::from(bitmap.width()) * factor).round().max(1.0) as u32;
        let height = (f64::from(bitmap.height()) * factor).round().max(1.0) as u32;
        let resized = bitmap
            .resize_exact(width, height, FilterType::Triangle)
            .into_rgba8();
        let input = webp_rust::ImageBuffer {
            width: width as usize,
            height: height as usize,
            rgba: resized.into_raw(),
        };
        for quality in [92.0, 85.0, 78.0, 68.0] {
            let config = webp_rust::LossyEncodingConfig {
                quality,
                ..Default::default()
            };
            let bytes = webp_rust::encode_lossy_with_config(&input, &config, None)
                .map_err(|_| ImageFailure::Unreadable)?;
            let header = "data:image/webp;base64,";
            if header.len() + 4 * bytes.len().div_ceil(3) <= MAX_IMAGE_CHARS {
                image.data_url = format!("{header}{}", STANDARD.encode(&bytes));
                image.size_bytes = bytes.len() as f64;
                image.mime_type = WEBP.into();
                resize_accessibility(image, width, height);
                return Ok(());
            }
        }
    }
    Err(ImageFailure::TooLarge)
}

fn resize_accessibility(image: &mut SavedImage, width: u32, height: u32) {
    let Some(accessibility) = image
        .metadata
        .get_mut("source")
        .and_then(|source| source.get_mut("accessibility"))
    else {
        return;
    };
    if accessibility["format"] != "element-tree" {
        return;
    }
    let size = &accessibility["imageSize"];
    let (Some(old_width), Some(old_height)) = (size["width"].as_f64(), size["height"].as_f64())
    else {
        return;
    };
    if old_width <= 0.0 || old_height <= 0.0 {
        return;
    }
    let width = f64::from(width);
    let height = f64::from(height);
    resize_node(
        &mut accessibility["root"],
        [width / old_width, height / old_height],
        [width, height],
    );
    accessibility["imageSize"] = json!({"width": width, "height": height});
}

fn resize_node(node: &mut Value, scale: [f64; 2], size: [f64; 2]) {
    let bounds = &node["bounds"];
    if let (Some(x), Some(y), Some(w), Some(h)) = (
        bounds["x"].as_f64(),
        bounds["y"].as_f64(),
        bounds["width"].as_f64(),
        bounds["height"].as_f64(),
    ) {
        let transform =
            |coordinate: f64, axis: usize| (coordinate * scale[axis]).round().min(size[axis]);
        let (left, top) = (transform(x, 0), transform(y, 1));
        let (right, bottom) = (transform(x + w, 0), transform(y + h, 1));
        node["bounds"] = if right > left && bottom > top {
            json!({"x": left, "y": top, "width": right - left, "height": bottom - top})
        } else {
            Value::Null
        };
    }
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children {
            resize_node(child, scale, size);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FakePlatform;
    use image::{ImageFormat, Rgba};

    #[test]
    fn recompresses_oversize_input_to_webp_and_rescales_capture_bounds() {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            2001,
            1,
            Rgba([128, 48, 23, 150]),
        ))
        .write_to(&mut png, ImageFormat::Png)
        .expect("capture image");
        let mut png = png.into_inner();
        png.resize(MAX_IMAGE_CHARS, 0);
        let mut image: SavedImage = serde_json::from_value(json!({
            "id":"capture", "name":"capture.png", "mimeType":"image/png", "sizeBytes":png.len(),
            "dataUrl":format!("data:image/png;base64,{}", STANDARD.encode(&png)),
            "source":{"kind":"snap-shot", "accessibility":{"format":"element-tree",
                "imageSize":{"width":2001, "height":1},
                "root":{"bounds":{"x":0,"y":0,"width":2001,"height":1},"children":[]}}}
        }))
        .expect("source image");
        futures::executor::block_on(fit_to_budget(&FakePlatform::default(), &mut image))
            .expect("compress image");
        assert_eq!(image.mime_type, "image/webp");
        assert!(image.data_url.len() <= MAX_IMAGE_CHARS);
        let bytes = decode_data_url(&image.data_url).expect("saved image bytes");
        let decoded = image::load_from_memory(&bytes).expect("valid WebP");
        assert_eq!(decoded.width(), 2000);
        assert_eq!(decoded.height(), 1);
        assert_eq!(decoded.into_rgba8().get_pixel(0, 0).0[3], 150);
        let accessibility = &image.metadata["source"]["accessibility"];
        assert_eq!(accessibility["imageSize"]["width"].as_f64(), Some(2000.0));
        assert_eq!(
            accessibility["root"]["bounds"]["width"].as_f64(),
            Some(2000.0)
        );
    }
}
