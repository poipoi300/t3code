//! Bounds for everything a device hub sends: still images and socket messages.
//!
//! The TypeScript client hands hub bytes to the browser, which decodes them under its own limits.
//! Rust hosts decode in the platform, so this client checks the shape and declared size of each
//! image before any decoder sees it. The caps below are stricter than TypeScript and are the only
//! place they are defined.

/// The largest image the hub may send in one response. Matches the server proxy's frame cap
/// (`t3-device` `mjpeg.rs`) and [`crate::device::AvccDemuxer::default`].
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
/// The longest side of a frame. An iPad Pro 13" is 2752 px; 8192 leaves room for 8K displays.
pub const MAX_FRAME_DIMENSION: u32 = 8192;
/// The most pixels in a frame (64 MiB as RGBA). Decoding allocates width × height × 4 bytes.
pub const MAX_FRAME_PIXELS: u64 = 16 * 1024 * 1024;
/// The largest message a socket peer may send us. Real control messages are under 1 KiB.
pub const MAX_CONTROL_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FrameError {
    #[error("empty frame")]
    Empty,
    #[error("frame is larger than the limit")]
    TooLarge,
    #[error("frame is not a PNG or JPEG image")]
    UnknownFormat,
    #[error("frame is truncated")]
    Truncated,
    #[error("frame is malformed")]
    Malformed,
    #[error("frame dimensions are outside the limit")]
    Dimensions,
}

/// An image that passed [`validate_image`]: its declared size is inside the caps and its structure
/// is complete from the first byte to the end marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceImage {
    pub mime: &'static str,
    pub width: u32,
    pub height: u32,
    pub bytes: std::rc::Rc<Vec<u8>>,
}

const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
const PNG_IEND: [u8; 12] = [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82];

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0_u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32_TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize];
    }
    !crc
}

/// Accepts a complete PNG or JPEG whose declared dimensions are within the caps.
pub fn validate_image(bytes: Vec<u8>) -> Result<DeviceImage, FrameError> {
    if bytes.is_empty() {
        return Err(FrameError::Empty);
    }
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(FrameError::TooLarge);
    }
    let (mime, (width, height)) = if bytes.starts_with(&PNG_SIGNATURE) {
        ("image/png", png_size(&bytes)?)
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        ("image/jpeg", jpeg_size(&bytes)?)
    } else {
        return Err(FrameError::UnknownFormat);
    };
    check_dimensions(width, height)?;
    Ok(DeviceImage {
        mime,
        width,
        height,
        bytes: std::rc::Rc::new(bytes),
    })
}

fn check_dimensions(width: u32, height: u32) -> Result<(), FrameError> {
    if width == 0
        || height == 0
        || width > MAX_FRAME_DIMENSION
        || height > MAX_FRAME_DIMENSION
        || u64::from(width) * u64::from(height) > MAX_FRAME_PIXELS
    {
        Err(FrameError::Dimensions)
    } else {
        Ok(())
    }
}

fn png_size(bytes: &[u8]) -> Result<(u32, u32), FrameError> {
    // Check trailer first so a truncated or altered IEND keeps reporting Truncated.
    if bytes.len() < 8 + 25 + PNG_IEND.len() || !bytes.ends_with(&PNG_IEND) {
        return Err(FrameError::Truncated);
    }
    // Signature, then IHDR: length 13, "IHDR", 13 bytes of data, CRC.
    let header = bytes.get(8..8 + 25).ok_or(FrameError::Truncated)?;
    if header[..4] != [0, 0, 0, 13] || &header[4..8] != b"IHDR" {
        return Err(FrameError::Malformed);
    }
    let width = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    let height = u32::from_be_bytes([header[12], header[13], header[14], header[15]]);
    let (depth, color, compression, filter, interlace) =
        (header[16], header[17], header[18], header[19], header[20]);
    let valid_depth = match color {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !valid_depth || compression != 0 || filter != 0 || interlace > 1 {
        return Err(FrameError::Malformed);
    }
    let header_crc = u32::from_be_bytes([header[21], header[22], header[23], header[24]]);
    if crc32(&header[4..21]) != header_crc {
        return Err(FrameError::Malformed);
    }
    let mut at = 8 + 25;
    let mut seen_idat = false;
    while at < bytes.len() {
        let chunk_header = bytes.get(at..at + 8).ok_or(FrameError::Truncated)?;
        let len_u32 = u32::from_be_bytes([
            chunk_header[0],
            chunk_header[1],
            chunk_header[2],
            chunk_header[3],
        ]);
        if len_u32 > 0x7FFF_FFFF {
            return Err(FrameError::Malformed);
        }
        let len = len_u32 as usize;
        let Some(end) = at.checked_add(12).and_then(|n| n.checked_add(len)) else {
            return Err(FrameError::Malformed);
        };
        if end > bytes.len() {
            return Err(FrameError::Truncated);
        }
        let crc = u32::from_be_bytes([
            bytes[end - 4],
            bytes[end - 3],
            bytes[end - 2],
            bytes[end - 1],
        ]);
        if crc32(&bytes[at + 4..end - 4]) != crc {
            return Err(FrameError::Malformed);
        }
        match &chunk_header[4..8] {
            b"IHDR" => return Err(FrameError::Malformed),
            b"IDAT" => seen_idat = true,
            b"IEND" => {
                return if seen_idat && len == 0 && end == bytes.len() {
                    Ok((width, height))
                } else {
                    Err(FrameError::Malformed)
                };
            }
            _ => {}
        }
        at = end;
    }
    Err(FrameError::Truncated)
}

fn jpeg_size(bytes: &[u8]) -> Result<(u32, u32), FrameError> {
    if bytes.len() < 4 || !bytes.ends_with(&[0xFF, 0xD9]) {
        return Err(FrameError::Truncated);
    }
    let mut at = 2;
    let mut dimensions: Option<(u32, u32)> = None;
    let mut seen_sos = false;
    loop {
        // Every segment starts with 0xFF; extra 0xFF bytes are fill.
        if *bytes.get(at).ok_or(FrameError::Truncated)? != 0xFF {
            return Err(FrameError::Malformed);
        }
        while bytes.get(at + 1) == Some(&0xFF) {
            at += 1;
        }
        let marker = *bytes.get(at + 1).ok_or(FrameError::Truncated)?;
        at += 2;
        match marker {
            0xD9 => {
                return if at == bytes.len() && seen_sos {
                    dimensions.ok_or(FrameError::Malformed)
                } else {
                    Err(FrameError::Malformed)
                };
            }
            // Markers that carry no length: stuffed 0x00, TEM, RSTn, SOI.
            0x00 | 0x01 | 0xD0..=0xD8 => return Err(FrameError::Malformed),
            _ => {}
        }
        let length = bytes.get(at..at + 2).ok_or(FrameError::Truncated)?;
        let length = usize::from(u16::from_be_bytes([length[0], length[1]]));
        if length < 2 {
            return Err(FrameError::Malformed);
        }
        let segment = bytes
            .get(at + 2..at + length)
            .ok_or(FrameError::Truncated)?;
        let is_frame = matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF);
        if is_frame {
            if dimensions.is_some() {
                return Err(FrameError::Malformed);
            }
            // Precision, height, width, component count, then three bytes per component.
            if segment.len() < 6 {
                return Err(FrameError::Malformed);
            }
            let components = usize::from(segment[5]);
            if segment[0] == 0
                || !(1..=4).contains(&components)
                || segment.len() < 6 + 3 * components
            {
                return Err(FrameError::Malformed);
            }
            let height = u32::from(u16::from_be_bytes([segment[1], segment[2]]));
            let width = u32::from(u16::from_be_bytes([segment[3], segment[4]]));
            dimensions = Some((width, height));
            at += length;
        } else if marker == 0xDA {
            if dimensions.is_none() {
                // Scan data before any frame header.
                return Err(FrameError::Malformed);
            }
            seen_sos = true;
            at += length;
            loop {
                let Some(offset) = bytes[at..].iter().position(|&b| b == 0xFF) else {
                    return Err(FrameError::Truncated);
                };
                at += offset;
                while bytes.get(at + 1) == Some(&0xFF) {
                    at += 1;
                }
                let scan_marker = *bytes.get(at + 1).ok_or(FrameError::Truncated)?;
                at += 2;
                match scan_marker {
                    0x00 | 0xD0..=0xD7 => continue,
                    0xD9 => {
                        return if at == bytes.len() {
                            dimensions.ok_or(FrameError::Malformed)
                        } else {
                            Err(FrameError::Malformed)
                        };
                    }
                    0x01 | 0xD8 => return Err(FrameError::Malformed),
                    _ => {
                        at -= 2;
                        break;
                    }
                }
            }
        } else {
            at += length;
        }
    }
}

#[cfg(test)]
#[path = "frame_tests.rs"]
pub(crate) mod tests;
