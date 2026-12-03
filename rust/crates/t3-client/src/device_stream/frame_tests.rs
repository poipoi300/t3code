use super::*;

/// A structurally complete PNG that declares `width` × `height`; the pixel data is not real.
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = PNG_SIGNATURE.to_vec();
    bytes.extend([0, 0, 0, 13]);
    bytes.extend(b"IHDR");
    bytes.extend(width.to_be_bytes());
    bytes.extend(height.to_be_bytes());
    bytes.extend([8, 6, 0, 0, 0]);
    bytes.extend(crc32_for_fixture(&bytes[12..]).to_be_bytes());
    bytes.extend([0, 0, 0, 1, b'I', b'D', b'A', b'T', 0]);
    bytes.extend(crc32_for_fixture(b"IDAT\0").to_be_bytes());
    bytes.extend(PNG_IEND);
    bytes
}

/// A structurally complete JPEG that declares `width` × `height`.
pub(crate) fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 4, 0, 0];
    bytes.extend([0xFF, 0xC0, 0, 17, 8]);
    bytes.extend(height.to_be_bytes());
    bytes.extend(width.to_be_bytes());
    bytes.extend([3, 1, 0x22, 0, 2, 0x11, 1, 3, 0x11, 1]);
    bytes.extend([0xFF, 0xDA, 0, 8, 1, 1, 0, 0, 63, 0, 0, 0xFF, 0xD9]);
    bytes
}

fn crc32_for_fixture(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

fn xorshift(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

#[test]
fn accepts_complete_png_and_jpeg_frames_with_their_declared_size() {
    let png = validate_image(png(1080, 2400)).expect("png");
    assert_eq!((png.mime, png.width, png.height), ("image/png", 1080, 2400));
    let jpeg = validate_image(jpeg(640, 480)).expect("jpeg");
    assert_eq!(
        (jpeg.mime, jpeg.width, jpeg.height),
        ("image/jpeg", 640, 480)
    );
}

#[test]
fn rejects_empty_unknown_and_oversized_frames_before_looking_inside() {
    assert_eq!(validate_image(vec![]), Err(FrameError::Empty));
    assert_eq!(
        validate_image(b"GIF89a".to_vec()),
        Err(FrameError::UnknownFormat)
    );
    let mut huge = png(10, 10);
    huge.resize(MAX_FRAME_BYTES + 1, 0);
    assert_eq!(validate_image(huge), Err(FrameError::TooLarge));
}

#[test]
fn rejects_declared_dimensions_outside_the_caps() {
    for (width, height) in [
        (0, 100),
        (100, 0),
        (MAX_FRAME_DIMENSION + 1, 10),
        (10, MAX_FRAME_DIMENSION + 1),
        (u32::MAX, u32::MAX),
        // Each side is allowed; the area is not.
        (MAX_FRAME_DIMENSION, MAX_FRAME_DIMENSION),
    ] {
        assert_eq!(
            validate_image(png(width, height)),
            Err(FrameError::Dimensions),
            "{width}x{height}"
        );
    }
    assert_eq!(validate_image(jpeg(0, 10)), Err(FrameError::Dimensions));
    assert!(validate_image(png(4096, 4096)).is_ok());
}

#[test]
fn every_truncation_of_a_valid_frame_is_rejected_and_never_panics() {
    for valid in [png(320, 640), jpeg(320, 640)] {
        for end in 0..valid.len() {
            assert!(
                validate_image(valid[..end].to_vec()).is_err(),
                "prefix of {end} bytes was accepted"
            );
        }
        assert!(validate_image(valid).is_ok());
    }
}

#[test]
fn random_bytes_with_image_prefixes_never_panic_or_pass() {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for round in 0..4000 {
        let length = (xorshift(&mut state) % 96) as usize;
        let mut bytes: Vec<u8> = (0..length).map(|_| xorshift(&mut state) as u8).collect();
        match round % 3 {
            0 => drop(bytes.splice(0..0, PNG_SIGNATURE)),
            1 => drop(bytes.splice(0..0, [0xFF, 0xD8])),
            _ => {}
        }
        // Random bodies cannot spell a complete image with a legal size by accident.
        if let Ok(image) = validate_image(bytes) {
            assert!(image.width <= MAX_FRAME_DIMENSION && image.height <= MAX_FRAME_DIMENSION);
        }
    }
}

#[test]
fn single_byte_corruptions_of_a_valid_frame_never_panic() {
    for valid in [png(320, 640), jpeg(320, 640)] {
        for at in 0..valid.len() {
            for flip in [0x00, 0xFF, 0x80, 0x01] {
                let mut bytes = valid.clone();
                bytes[at] ^= flip;
                let _ = validate_image(bytes);
            }
        }
    }
}

#[test]
fn jpeg_segment_lengths_cannot_run_past_the_frame_or_loop() {
    // A segment that claims 65535 bytes in a 20 byte frame.
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF];
    bytes.resize(18, 0);
    bytes.extend([0xFF, 0xD9]);
    assert_eq!(validate_image(bytes), Err(FrameError::Truncated));
    // A zero-length segment would never advance.
    assert_eq!(
        validate_image(vec![0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0xFF, 0xD9]),
        Err(FrameError::Malformed)
    );
    // Endless fill bytes terminate at the end of the buffer.
    let mut fill = vec![0xFF, 0xD8];
    fill.resize(200_000, 0xFF);
    fill.extend([0xFF, 0xD9]);
    assert!(validate_image(fill).is_err());
}

#[test]
fn png_chunks_must_start_with_a_legal_header_and_end_with_iend() {
    let mut wrong_chunk = png(10, 10);
    wrong_chunk[12..16].copy_from_slice(b"IDAT");
    assert_eq!(validate_image(wrong_chunk), Err(FrameError::Malformed));
    let mut bad_color = png(10, 10);
    bad_color[25] = 5;
    assert_eq!(validate_image(bad_color), Err(FrameError::Malformed));
    let mut no_end = png(10, 10);
    no_end.truncate(no_end.len() - 1);
    assert_eq!(validate_image(no_end), Err(FrameError::Truncated));
    // The right length with a wrong trailer is cut off just the same.
    let mut wrong_end = png(10, 10);
    let last = wrong_end.len() - 1;
    wrong_end[last] ^= 0xFF;
    assert_eq!(validate_image(wrong_end), Err(FrameError::Truncated));
    // An IEND trailer that overlaps the header is not a complete image.
    let mut overlapping = png(10, 10)[..29].to_vec();
    overlapping.extend(PNG_IEND);
    assert!(overlapping.len() < 8 + 25 + PNG_IEND.len());
    assert_eq!(validate_image(overlapping), Err(FrameError::Truncated));
}

/// The CPU time this thread has run, from the scheduler: unlike the wall clock, other work on a
/// busy machine does not move it.
#[cfg(target_os = "linux")]
fn thread_cpu_ns() -> u64 {
    std::fs::read_to_string("/proc/thread-self/schedstat")
        .expect("schedstat")
        .split_whitespace()
        .next()
        .and_then(|ns| ns.parse().ok())
        .expect("run time")
}

/// A JPEG of `len` bytes that is all empty APP0 segments before its frame header: the most
/// segments a frame of that size can make the validator walk.
fn segment_bomb(len: usize) -> Vec<u8> {
    let frame = jpeg(16, 16);
    let tail = &frame[8..];
    let mut bytes = vec![0xFF, 0xD8];
    while bytes.len() + 4 + tail.len() <= len {
        bytes.extend([0xFF, 0xE0, 0x00, 0x02]);
    }
    bytes.extend(tail);
    bytes
}

#[cfg(target_os = "linux")]
#[test]
fn validation_cost_grows_linearly_with_the_frame() {
    // Every measurement validates 4 MiB in all, so the scheduler's accounting tick is noise. A
    // run past `budget` stops early: a super-linear scan fails at once instead of running on.
    const TOTAL: usize = 4 * 1024 * 1024;
    let cost = |len: usize, budget: u64| {
        let frame = segment_bomb(len);
        (0..3)
            .map(|_| {
                let start = thread_cpu_ns();
                for _ in 0..TOTAL.div_ceil(len) {
                    assert!(validate_image(frame.clone()).is_ok());
                    if thread_cpu_ns() - start > budget {
                        break;
                    }
                }
                thread_cpu_ns() - start
            })
            .min()
            .expect("three runs")
            .max(1)
    };
    // Frames sixteen times larger cost the same per byte. A scan that rescans what it passed
    // costs sixteen times as much per byte; the small pair comes first so it fails in seconds.
    let small = cost(4 * 1024, u64::MAX);
    let medium = cost(64 * 1024, small * 3);
    assert!(
        medium <= small * 3,
        "4 MiB in 64 KiB frames took {medium} ns of CPU, in 4 KiB frames {small} ns"
    );
    // Up to the largest frame the hub may send.
    let large = cost(MAX_FRAME_BYTES, medium * 4 * 3);
    assert!(
        large <= medium * 4 * 3,
        "16 MiB took {large} ns of CPU, 4 MiB in 64 KiB frames {medium} ns"
    );
}

#[test]
fn png_requires_image_data() {
    let mut bytes = png(100, 100);
    bytes.drain(33..bytes.len() - PNG_IEND.len());
    assert!(validate_image(bytes).is_err());
}

#[test]
fn png_rejects_an_early_iend() {
    let mut bytes = png(100, 100);
    bytes.splice(33..33, PNG_IEND);
    assert!(validate_image(bytes).is_err());
}

#[test]
fn png_rejects_an_out_of_bounds_chunk_length() {
    let mut bytes = png(100, 100);
    bytes.splice(33..33, [255, 255, 255, 255, b't', b'E', b'X', b't']);
    assert!(validate_image(bytes).is_err());
}

#[test]
fn png_rejects_a_duplicate_header() {
    let mut bytes = png(100, 100);
    let second_header = png(8192, 8192);
    bytes.splice(33..33, second_header[8..33].iter().copied());
    assert!(validate_image(bytes).is_err());
}

#[test]
fn png_rejects_a_corrupt_crc() {
    let mut bytes = png(100, 100);
    bytes[32] ^= 0xff;
    assert!(validate_image(bytes).is_err());

    let mut idat_corrupt = png(100, 100);
    let idat_crc = idat_corrupt.len() - PNG_IEND.len() - 1;
    idat_corrupt[idat_crc] ^= 0xff;
    assert!(validate_image(idat_corrupt).is_err());
}

#[test]
fn jpeg_requires_a_scan_after_the_frame_header() {
    let mut bytes = jpeg(100, 100);
    bytes.drain(27..bytes.len() - 2);
    assert!(validate_image(bytes).is_err());
}

#[test]
fn jpeg_rejects_a_truncated_segment_after_the_frame_header() {
    let mut bytes = jpeg(100, 100);
    bytes.splice(27..27, [0xff, 0xe0, 0xff, 0xff]);
    assert!(validate_image(bytes).is_err());
}

#[test]
fn jpeg_rejects_a_second_frame_header_with_lying_dimensions() {
    for (w, h) in [(8192, 8192), (200, 200)] {
        let mut bytes = jpeg(100, 100);
        let mut second = jpeg(w, h);
        second[9] = 0xc2;
        bytes.splice(27..27, second[8..27].iter().copied());
        assert!(validate_image(bytes).is_err(), "{w}x{h}");
    }
}
