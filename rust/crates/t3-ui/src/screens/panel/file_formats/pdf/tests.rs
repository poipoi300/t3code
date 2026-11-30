use super::{super::hostile, *};

const PAGES: &[u8] = include_bytes!("../../../../../tests/fixtures/preview/pages.pdf");

/// Width, height and the number of dark pixels of a drawn page.
fn drawn(image: &PageImage) -> (u32, u32, usize) {
    let decoder = png::Decoder::new(image.png.as_slice());
    let mut reader = decoder.read_info().expect("png header");
    let mut pixels = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut pixels).expect("png frame");
    let dark = pixels[..info.buffer_size()]
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|pixel| pixel[0] < 128)
        .count();
    (info.width, info.height, dark)
}

#[test]
fn each_page_is_drawn_at_its_own_shape() {
    let document = Document::open(PAGES).expect("opens");
    assert_eq!(document.pages(), 2);
    let (width, height, dark) = drawn(&document.render(0).expect("first"));
    assert_eq!((width, height), (1600, 2400));
    assert!(dark > 100, "the text is drawn: {dark}");
    let (width, height, _) = drawn(&document.render(1).expect("second"));
    assert_eq!((width, height), (1600, 1066));
    assert!(matches!(document.render(2), Err(PdfError::Page)));
}

#[test]
fn a_page_never_exceeds_the_pixel_bounds() {
    for (width, height) in [
        (200.0, 200.0),
        (1e9, 1e9),
        (10.0, 1e6),
        (1e6, 10.0),
        (4000.0, 4000.0),
    ] {
        let Some(scale) = page_scale(width, height) else {
            // Too thin to be one pixel wide once its length fits.
            assert!(
                width.max(height) / width.min(height) > 4096.0,
                "{width}x{height}"
            );
            continue;
        };
        let (w, h) = (width * scale, height * scale);
        assert!(
            w <= 4096.0 && h <= 4096.0 && w * h <= 4_004_000.0,
            "{w}x{h}"
        );
    }
    for (width, height) in [
        (0.0, 1.0),
        (-1.0, 1.0),
        (f32::NAN, 1.0),
        (f32::INFINITY, 1.0),
    ] {
        assert_eq!(page_scale(width, height), None);
    }
}

#[test]
fn a_document_past_two_thousand_pages_is_refused() {
    let count = 2001;
    let kids = (0..count)
        .map(|n| format!("{} 0 R ", n + 3))
        .collect::<String>();
    let mut objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (
            2,
            format!("<< /Type /Pages /Count {count} /Kids [{kids}] >>").into_bytes(),
        ),
    ];
    objects.extend((0..count).map(|n| {
        (
            n + 3,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 9 9] >>".to_vec(),
        )
    }));
    assert!(matches!(
        Document::open(&hostile::pdf(&objects)),
        Err(PdfError::TooManyPages)
    ));
}

#[test]
fn garbage_is_damaged() {
    for bytes in [
        &b""[..],
        b"%PDF-1.7 and nothing else",
        b"not a pdf",
        &PAGES[..40],
    ] {
        assert!(matches!(Document::open(bytes), Err(PdfError::Damaged)));
    }
}
