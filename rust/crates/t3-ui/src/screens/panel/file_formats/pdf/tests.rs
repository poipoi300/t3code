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
    let first = document.render(0).expect("first");
    assert_eq!(first.size, PageSize::checked(200.0, 300.0).expect("size"));
    let (width, height, dark) = drawn(&first);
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

#[test]
fn each_page_reads_its_own_text_for_find() {
    let document = Document::open(PAGES).expect("opens");
    let first = document.text(0).expect("first");
    assert_eq!(first.text.trim(), "First page");
    assert_eq!(first.size, PageSize::checked(200.0, 300.0).expect("size"));
    let second = document.text(1).expect("second");
    assert_eq!(second.text.trim(), "Second page");
    assert_eq!(second.size, PageSize::checked(300.0, 200.0).expect("size"));
    assert!(matches!(document.text(2), Err(PdfError::Page)));
}

/// A one-page document whose page shows `content` in Helvetica as `/F1`.
fn text_page(content: &str) -> Document {
    let objects = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Count 1 /Kids [4 0 R] >>".to_vec()),
        (3, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
        (
            4,
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 5 0 R /Resources << /Font << /F1 3 0 R >> >> >>"
                .to_vec(),
        ),
        (5, hostile::pdf_stream("", content.as_bytes())),
    ];
    Document::open(&hostile::pdf(&objects)).expect("opens")
}

#[test]
fn a_moved_baseline_reads_as_a_new_line_and_a_gap_as_a_space() {
    let document = text_page(
        "BT /F1 12 Tf 72 720 Td (Hello) Tj 60 0 Td (there) Tj -60 -20 Td (next) Tj (line) Tj ET",
    );
    assert_eq!(
        document.text(0).expect("text").text,
        "Hello there\nnextline"
    );
}

#[test]
fn a_page_answers_at_most_one_byte_past_a_whole_search() {
    // A page that shows the same run of text far past the limit.
    let line = "(abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyzabcdefghij) Tj ";
    let document = text_page(&format!("BT /F1 1 Tf {} ET", line.repeat(70_000)));
    let text = document.text(0).expect("text").text;
    assert_eq!(text.len(), MAX_PAGE_TEXT);
}

#[test]
fn page_text_is_counted_in_utf16_units_as_ts_counts_it() {
    let mut text = PageText::default();
    text.push(&"é".repeat(MAX_PAGE_TEXT - 1));
    text.push("𝄞");
    text.push("a");
    assert_eq!(text.out.encode_utf16().count(), MAX_PAGE_TEXT);
    assert!(text.out.ends_with("éa"));
}
