use std::{io::Write as _, time::Duration};

use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

use super::*;

const DOCX: &[u8] = include_bytes!("../../../../../tests/fixtures/preview/report.docx");
const XLSX: &[u8] = include_bytes!("../../../../../tests/fixtures/preview/book.xlsx");
const PPTX: &[u8] = include_bytes!("../../../../../tests/fixtures/preview/deck.pptx");

/// A deflated ZIP package of `parts`.
pub(in super::super) fn package(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in parts {
        zip.start_file(*name, options).expect("entry");
        zip.write_all(bytes).expect("part");
    }
    zip.finish().expect("package").into_inner()
}

/// Bytes that do not compress, so that a package's size can be chosen.
fn noise(length: usize) -> Vec<u8> {
    let mut state = 0x9e37_79b9_u32;
    (0..length)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as u8
        })
        .collect()
}

pub(in super::super) fn docx(body: &str) -> Vec<u8> {
    let document = format!("<w:document><w:body>{body}</w:body></w:document>");
    package(&[("word/document.xml", document.as_bytes())])
}

fn paragraph(text: &str) -> String {
    format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>")
}

fn rels(entries: &[(&str, &str, &str)]) -> String {
    let entries = entries
        .iter()
        .map(|(id, kind, target)| {
            format!(r#"<Relationship Id="{id}" Type="http://x/{kind}" Target="{target}"/>"#)
        })
        .collect::<String>();
    format!("<Relationships>{entries}</Relationships>")
}

/// A one-sheet workbook around `sheet_data`, with `extra` parts.
fn xlsx_with(sheet_data: &str, extra: &[(&str, &[u8])]) -> Vec<u8> {
    let workbook =
        r#"<workbook><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let sheet = format!("<worksheet><sheetData>{sheet_data}</sheetData></worksheet>");
    let mut parts = vec![
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
    ];
    parts.extend_from_slice(extra);
    package(&parts)
}

fn xlsx(sheet_data: &str) -> Vec<u8> {
    xlsx_with(sheet_data, &[])
}

/// A presentation whose slide list names `ids` of the one slide part, `slide`.
fn pptx(ids: usize, slide: &str) -> Vec<u8> {
    let list = r#"<p:sldId id="256" r:id="rId1"/>"#.repeat(ids);
    let presentation = format!("<p:presentation><p:sldIdLst>{list}</p:sldIdLst></p:presentation>");
    let rels = rels(&[("rId1", "slide", "slides/slide1.xml")]);
    package(&[
        ("ppt/presentation.xml", presentation.as_bytes()),
        ("ppt/_rels/presentation.xml.rels", rels.as_bytes()),
        ("ppt/slides/slide1.xml", slide.as_bytes()),
    ])
}

fn forever() -> std::sync::Arc<Stop> {
    Stop::after(Duration::from_secs(3600))
}

fn open_under(kind: OfficeKind, bytes: &[u8], limits: Limits) -> Result<Document, OfficeError> {
    Document::open(kind, bytes, limits, &forever())
}

fn open(kind: OfficeKind, bytes: &[u8]) -> Result<Document, OfficeError> {
    open_under(kind, bytes, Limits::HELPER)
}

fn refusal(kind: OfficeKind, bytes: &[u8]) -> OfficeError {
    match open(kind, bytes) {
        Ok(_) => panic!("opened"),
        Err(error) => error,
    }
}

fn blocks(document: &Document, section: usize) -> Vec<Block> {
    (0..document.outline.sections[section].pages)
        .flat_map(|page| match document.part(section, page, 0) {
            Some(Part::Blocks(blocks)) => blocks,
            other => panic!("{other:?}"),
        })
        .collect()
}

fn grid(document: &Document, section: usize, page: u32, column: u32) -> Vec<Vec<String>> {
    match document.part(section, page, column) {
        Some(Part::Grid { rows, .. }) => rows,
        other => panic!("{other:?}"),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn item(level: u8, text: &str) -> Block {
    Block::Item {
        level,
        text: text.to_owned(),
    }
}

fn plain(text: &str) -> Block {
    Block::Paragraph(text.to_owned())
}

#[test]
fn a_word_document_reads_headings_lists_and_tables() {
    let document = open(OfficeKind::Word, DOCX).expect("opens");
    assert!(!document.outline.truncated);
    assert_eq!(
        blocks(&document, 0),
        [
            Block::Heading {
                level: 1,
                text: "Quarterly report".into()
            },
            plain("Revenue grew in R&D and sales."),
            item(0, "North region"),
            item(1, "Coastal offices"),
            Block::Table(vec![
                strings(&["Region", "Total"]),
                strings(&["North", "12"])
            ]),
            plain("kept"),
        ]
    );
}

#[test]
fn a_workbook_reads_values_formats_and_sheet_order() {
    let document = open(OfficeKind::Workbook, XLSX).expect("opens");
    assert_eq!(
        document.outline.sections,
        [
            Section {
                title: "Totals".into(),
                rows: 3,
                columns: 2,
                pages: 1
            },
            Section {
                title: "Long".into(),
                rows: 250,
                columns: 1,
                pages: 3
            },
        ]
    );
    assert_eq!(
        grid(&document, 0, 0, 0),
        [
            strings(&["Region", "Total"]),
            strings(&["North", "12.5"]),
            strings(&["2025-01-01", "TRUE"]),
        ]
    );
    let last = grid(&document, 1, 2, 0);
    assert_eq!(last.len(), 50);
    assert_eq!(last[49], ["entry 250"]);
    assert_eq!(document.part(1, 3, 0), None, "a page past the last");
    assert_eq!(document.part(2, 0, 0), None, "a sheet past the last");
    assert_eq!(document.part(1, 0, 1), None, "a column page past the last");
}

#[test]
fn a_presentation_reads_slides_in_the_listed_order() {
    let document = open(OfficeKind::Presentation, PPTX).expect("opens");
    assert_eq!(
        document
            .outline
            .sections
            .iter()
            .map(|slide| slide.title.as_str())
            .collect::<Vec<_>>(),
        ["Launch plan", "Owners"]
    );
    assert_eq!(
        blocks(&document, 0),
        [plain("Ship the preview"), item(1, "Measure it")]
    );
    assert_eq!(
        blocks(&document, 1),
        [Block::Table(vec![
            strings(&["Owner", "Due"]),
            strings(&["Ada", "May"])
        ])]
    );
}

#[test]
fn number_formats_and_dates_follow_the_workbook() {
    assert_eq!(classify("0.00%"), Format::Percent);
    assert_eq!(classify("yyyy-mm-dd"), Format::Date);
    assert_eq!(classify("mmm"), Format::Date);
    assert_eq!(classify("h:mm AM/PM"), Format::Time);
    assert_eq!(classify("d/m/yy h:mm"), Format::DateTime);
    assert_eq!(classify("#,##0 \"days\";[Red]-#,##0"), Format::Plain);
    assert_eq!(classify("[$-409]0.00"), Format::Plain);
    assert_eq!(
        date_text(1.0, Format::Date, false).as_deref(),
        Some("1900-01-01")
    );
    assert_eq!(
        date_text(61.0, Format::Date, false).as_deref(),
        Some("1900-03-01")
    );
    assert_eq!(
        date_text(0.0, Format::Date, true).as_deref(),
        Some("1904-01-01")
    );
    assert_eq!(
        date_text(45658.5, Format::DateTime, false).as_deref(),
        Some("2025-01-01 12:00")
    );
    assert_eq!(
        date_text(0.25, Format::Time, false).as_deref(),
        Some("06:00:00")
    );
    assert_eq!(date_text(-1.0, Format::Date, false), None);
    assert_eq!(date_text(1e300, Format::Date, false), None);
    assert_eq!(date_text(f64::NAN, Format::Date, false), None);
    for (stored, shown) in [("0.30000000000000004", "0.3"), ("12", "12")] {
        assert_eq!(number_text(stored), shown);
    }
}

#[test]
fn text_boxes_fallbacks_and_nested_tables_read_once() {
    let cell = |inner: &str| format!("<w:tbl><w:tr><w:tc>{inner}</w:tc></w:tr></w:tbl>");
    let body = format!(
        "<w:p><w:r><w:t>outer</w:t><mc:AlternateContent><mc:Choice><w:txbxContent>{}</w:txbxContent></mc:Choice><mc:Fallback><w:txbxContent>{}</w:txbxContent></mc:Fallback></mc:AlternateContent></w:r></w:p>{}",
        paragraph("boxed"),
        paragraph("boxed again"),
        cell(&format!("{}{}", paragraph("a"), cell(&paragraph("b")))),
    );
    let document = open(OfficeKind::Word, &docx(&body)).expect("opens");
    assert_eq!(
        blocks(&document, 0),
        [
            plain("boxed"),
            plain("outer"),
            Block::Table(vec![strings(&["a b"])]),
        ]
    );
}

#[test]
fn tracked_changes_keep_the_current_text_and_formatting() {
    let body = concat!(
        "<w:p><w:pPr><w:pPrChange><w:pPr><w:numPr><w:ilvl w:val=\"2\"/></w:numPr></w:pPr></w:pPrChange></w:pPr>",
        "<w:r><w:t>now a paragraph</w:t></w:r></w:p>",
        "<w:p><w:moveFrom><w:r><w:t>moved </w:t></w:r></w:moveFrom><w:moveTo><w:r><w:t>moved </w:t></w:r></w:moveTo>",
        "<w:ins><w:r><w:t>added</w:t></w:r></w:ins></w:p>",
    );
    let document = open(OfficeKind::Word, &docx(body)).expect("opens");
    assert_eq!(
        blocks(&document, 0),
        [plain("now a paragraph"), plain("moved added")]
    );
}

#[test]
fn utf_16_parts_are_read() {
    let xml = format!(
        "\u{feff}<w:document><w:body>{}</w:body></w:document>",
        paragraph("wide é")
    );
    let utf16 = xml
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect::<Vec<_>>();
    let document =
        open(OfficeKind::Word, &package(&[("word/document.xml", &utf16)])).expect("opens");
    assert_eq!(blocks(&document, 0), [plain("wide é")]);
}

#[test]
fn long_documents_are_paged_and_tables_split() {
    let rows = "<w:tr><w:tc><w:p/></w:tc></w:tr>".repeat(120);
    let body = format!("{}<w:tbl>{rows}</w:tbl>", paragraph("line").repeat(200));
    let document = open(OfficeKind::Word, &docx(&body)).expect("opens");
    let pages = document.outline.sections[0].pages;
    assert!(pages >= 5, "{pages}");
    for page in 0..pages {
        let Some(Part::Blocks(part)) = document.part(0, page, 0) else {
            panic!("page {page}");
        };
        let weight: usize = part.iter().map(Block::weight).sum();
        assert!(weight <= 60, "page {page} weighs {weight}");
    }
    assert_eq!(
        blocks(&document, 0)
            .iter()
            .filter_map(|block| match block {
                Block::Table(rows) => Some(rows.len()),
                _ => None,
            })
            .collect::<Vec<_>>(),
        [50, 50, 20]
    );
}

#[test]
fn entity_declarations_are_refused_and_never_expanded() {
    let mut entities = String::from("<!ENTITY a0 \"ha\">");
    for level in 1..10 {
        let inner = format!("&a{};", level - 1).repeat(10);
        entities.push_str(&format!("<!ENTITY a{level} \"{inner}\">"));
    }
    let laughs = format!(
        "<!DOCTYPE d [{entities}]><w:document><w:body>{}</w:body></w:document>",
        paragraph("&a9;")
    );
    let bytes = package(&[("word/document.xml", laughs.as_bytes())]);
    assert_eq!(refusal(OfficeKind::Word, &bytes), OfficeError::Declarations);
    // An entity nothing declared, in text and in an attribute.
    let bytes = docx(&paragraph("&xxe;"));
    assert_eq!(refusal(OfficeKind::Word, &bytes), OfficeError::Declarations);
    let bytes = docx("<w:p><w:pPr><w:pStyle w:val=\"&xxe;\"/></w:pPr></w:p>");
    assert_eq!(refusal(OfficeKind::Word, &bytes), OfficeError::Xml);
}

#[test]
fn deep_nesting_is_refused_in_every_part() {
    let deep = format!("{}{}", "<a>".repeat(100_000), "</a>".repeat(100_000));
    let shared = xlsx_with("", &[("xl/sharedStrings.xml", deep.as_bytes())]);
    for (part, kind, bytes) in [
        ("document", OfficeKind::Word, docx(&deep)),
        ("sheet", OfficeKind::Workbook, xlsx(&deep)),
        ("slide", OfficeKind::Presentation, pptx(1, &deep)),
        ("shared strings", OfficeKind::Workbook, shared),
    ] {
        assert_eq!(
            open(kind, &bytes).err(),
            Some(OfficeError::Nesting),
            "{part}"
        );
    }
    // 19 tables in one another are 62 elements deep, under the limit of 64.
    let nested = format!(
        "{}{}{}",
        "<w:tbl><w:tr><w:tc>".repeat(19),
        paragraph("deepest"),
        "</w:tc></w:tr></w:tbl>".repeat(19)
    );
    let document = open(OfficeKind::Word, &docx(&nested)).expect("opens");
    assert_eq!(
        blocks(&document, 0),
        [Block::Table(vec![strings(&["deepest"])])]
    );
}

#[test]
fn malformed_packages_say_why() {
    assert_eq!(
        refusal(OfficeKind::Word, b"PK\x03\x04 no directory"),
        OfficeError::Damaged
    );
    // An encrypted office file is a compound file, not a ZIP package.
    assert_eq!(
        refusal(
            OfficeKind::Word,
            b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1 encrypted"
        ),
        OfficeError::Damaged
    );
    let mut cut = DOCX.to_vec();
    cut.truncate(cut.len() - 30);
    assert_eq!(refusal(OfficeKind::Word, &cut), OfficeError::Damaged);
    let other = package(&[("hello.txt", b"hi")]);
    for kind in [
        OfficeKind::Word,
        OfficeKind::Workbook,
        OfficeKind::Presentation,
    ] {
        assert_eq!(refusal(kind, &other), OfficeError::NotOffice);
    }
    assert_eq!(
        refusal(OfficeKind::Word, &docx("<w:p><w:r></w:p></w:r>")),
        OfficeError::Xml
    );
    assert_eq!(
        refusal(
            OfficeKind::Word,
            &package(&[("word/document.xml", b"<a><b>")])
        ),
        OfficeError::Xml
    );
    assert_eq!(
        refusal(
            OfficeKind::Word,
            &package(&[("word/document.xml", b"\xc3\x28")])
        ),
        OfficeError::Xml
    );
    assert_eq!(
        refusal(OfficeKind::Presentation, &pptx(0, "<p:sld/>")),
        OfficeError::NoSlides
    );
}

#[test]
fn a_package_with_too_many_entries_is_refused_before_it_is_read() {
    let names = (0..2049).map(|n| format!("n{n}")).collect::<Vec<_>>();
    let parts = names
        .iter()
        .map(|name| (name.as_str(), &b""[..]))
        .collect::<Vec<_>>();
    assert_eq!(
        refusal(OfficeKind::Word, &package(&parts)),
        OfficeError::TooManyEntries
    );
}

#[test]
fn relationship_targets_never_leave_the_package() {
    assert_eq!(
        resolve("xl", "worksheets/a.xml").as_deref(),
        Some("xl/worksheets/a.xml")
    );
    assert_eq!(resolve("xl", "/xl/b.xml").as_deref(), Some("xl/b.xml"));
    assert_eq!(resolve("xl", "../c.xml").as_deref(), Some("c.xml"));
    assert_eq!(resolve("xl", "../../etc/passwd"), None);
    assert_eq!(resolve("ppt", "./slides/../../.."), None);
}

#[test]
fn a_part_that_inflates_past_its_cap_is_refused() {
    // 80 MiB of spaces in a few kilobytes.
    let bomb = vec![b' '; 80 * 1024 * 1024];
    let styles = package(&[
        ("word/styles.xml", &bomb[..9 * 1024 * 1024]),
        ("word/document.xml", b"<w:document/>"),
    ]);
    assert!(styles.len() < 64 * 1024);
    assert_eq!(refusal(OfficeKind::Word, &styles), OfficeError::Expanded);
    let shared = xlsx_with("", &[("xl/sharedStrings.xml", &bomb)]);
    assert_eq!(
        refusal(OfficeKind::Workbook, &shared),
        OfficeError::Expanded
    );
}

#[test]
fn a_package_that_expands_past_the_ratio_is_refused() {
    // 4 MiB of one part, read again for each of three entries of the slide list: past the 8 MiB
    // floor of the ratio, which a package this small cannot raise.
    let slide = format!("<p:sld>{}</p:sld>", " ".repeat(4 * 1024 * 1024));
    let bytes = pptx(3, &slide);
    assert!(bytes.len() * 200 < 8 * 1024 * 1024, "{}", bytes.len());
    assert_eq!(
        refusal(OfficeKind::Presentation, &bytes),
        OfficeError::Expanded
    );
    open(OfficeKind::Presentation, &pptx(2, "<p:sld/>"))
        .expect("a slide named twice is read twice");
}

#[test]
fn a_slide_list_is_capped_and_so_is_what_it_reads_again() {
    let document = open(OfficeKind::Presentation, &pptx(10_000, "<p:sld/>")).expect("opens");
    assert_eq!(document.outline.sections.len(), 500);
    assert!(document.outline.truncated);
}

#[test]
fn a_huge_word_body_is_cut_and_says_so() {
    // 40 MiB of paragraphs: the first 4 MiB of the body are read.
    let body = paragraph("words").repeat(1_000_000);
    let bytes = [docx(&body)].concat();
    let document = open(OfficeKind::Word, &bytes).expect("opens");
    assert!(document.outline.truncated);
    let read = blocks(&document, 0).len();
    assert!((10_000..=50_000).contains(&read), "{read}");
}

#[test]
fn a_shared_string_referenced_many_times_costs_the_text_budget_once() {
    let shared = format!("<sst><si><t>{}</t></si></sst>", "x".repeat(5_000));
    // 100,000 cells of 4 KiB each would be 400 MiB; 1 MiB of cell text is kept, 4 KiB a cell.
    let cells = (1..=2_000)
        .map(|row| {
            let cells = r#"<c t="s"><v>0</v></c>"#.repeat(50);
            format!(r#"<row r="{row}">{cells}</row>"#)
        })
        .collect::<String>();
    let bytes = xlsx_with(&cells, &[("xl/sharedStrings.xml", shared.as_bytes())]);
    let document = open(OfficeKind::Workbook, &bytes).expect("opens");
    assert!(document.outline.truncated);
    let Content::Sheets(sheets) = &document.content else {
        panic!("sheets");
    };
    let kept: usize = sheets[0]
        .0
        .values()
        .flatten()
        .map(|(_, value)| value.len())
        .sum();
    assert_eq!(kept, 1024 * 1024);
    assert_eq!(
        sheets[0].0.values().flatten().map(|(_, v)| v.len()).max(),
        Some(4096)
    );
    assert_eq!(document.outline.sections[0].rows, 2_000);
}

#[test]
fn a_shared_string_table_past_its_budgets_is_bounded() {
    let many = format!("<sst>{}</sst>", "<si/>".repeat(1_000_001));
    let bytes = xlsx_with(
        "",
        &[
            ("xl/sharedStrings.xml", many.as_bytes()),
            ("noise", &noise(64 * 1024)),
        ],
    );
    assert_eq!(refusal(OfficeKind::Workbook, &bytes), OfficeError::TooMuch);
    // Long entries past the table's text budget stay in place, empty.
    let long = format!("<si><t>{}</t></si>", "y".repeat(4096));
    let table = format!(
        "<sst>{}<si><t>last</t></si></sst>",
        // 2048 of them are the 8 MiB the table may hold.
        long.repeat(2048)
    );
    let row = r#"<row r="1"><c t="s"><v>2048</v></c><c t="s"><v>99999999999</v></c><c t="s"><v>-1</v></c></row>"#;
    let bytes = xlsx_with(
        row,
        &[
            ("xl/sharedStrings.xml", table.as_bytes()),
            ("noise", &noise(64 * 1024)),
        ],
    );
    let document = open(OfficeKind::Workbook, &bytes).expect("opens");
    assert!(document.outline.truncated);
    assert_eq!(grid(&document, 0, 0, 0), [strings(&["", "", ""])]);
}

#[test]
fn cell_coordinates_are_bounded_before_anything_is_stored() {
    let at = |reference: &str, row: u32| {
        xlsx(&format!(
            r#"<row r="{row}"><c r="{reference}"><v>1</v></c></row>"#
        ))
    };
    for reference in ["ZZZZ1", "A0", "a1", "1A", "", "A99999999"] {
        assert_eq!(
            refusal(OfficeKind::Workbook, &at(reference, 1)),
            OfficeError::Coordinates,
            "{reference}"
        );
    }
    assert_eq!(
        refusal(OfficeKind::Workbook, &at("A2", 1)),
        OfficeError::Coordinates
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &at("A0", 0)),
        OfficeError::Coordinates
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &at("A1", u32::MAX)),
        OfficeError::Coordinates
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &at("A250001", 250_001)),
        OfficeError::RowLimit
    );
    // Two cells in far corners span more grid positions than the preview takes on.
    let corners = xlsx(
        r#"<row r="1"><c r="AMJ1"><v>1</v></c></row><row r="10000"><c r="A10000"><v>1</v></c></row>"#,
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &corners),
        OfficeError::CellLimit
    );
    // A column past the limit is dropped, not refused.
    let wide = open(OfficeKind::Workbook, &at("AMK1", 1)).expect("opens");
    assert!(wide.outline.truncated);
    assert_eq!(wide.outline.sections[0].columns, 0);
}

#[test]
fn wide_sheets_page_their_columns() {
    let row = r#"<row r="1"><c r="A1"><v>1</v></c><c r="BA1"><v>2</v></c></row>"#;
    let document = open(OfficeKind::Workbook, &xlsx(row)).expect("opens");
    assert_eq!(document.outline.sections[0].columns, 53);
    let second = grid(&document, 0, 0, 1);
    assert_eq!(second, [strings(&["", "", "2"])]);
    assert_eq!(grid(&document, 0, 0, 0)[0].len(), 50);
}

#[test]
fn a_sheet_list_is_capped() {
    let sheet = r#"<sheet name="S" sheetId="1" r:id="rId1"/>"#.repeat(101);
    let workbook = format!("<workbook><sheets>{sheet}</sheets></workbook>");
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let bytes = package(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", b"<worksheet/>"),
    ]);
    assert_eq!(refusal(OfficeKind::Workbook, &bytes), OfficeError::Sheets);
}

#[test]
fn a_tag_with_a_flood_of_attributes_is_refused() {
    let attributes = (0..200_000)
        .map(|n| format!(" a{n}=\"\""))
        .collect::<String>();
    let bytes = docx(&format!(
        "<w:p><w:pPr><w:pStyle{attributes}/></w:pPr></w:p>"
    ));
    assert_eq!(refusal(OfficeKind::Word, &bytes), OfficeError::TooMuch);
}

#[test]
fn the_in_process_limits_are_small_and_say_a_larger_budget_would_help() {
    // Under the body's byte cap, over the event cap.
    let events = docx(&"<a/>".repeat(220_000));
    open(OfficeKind::Word, &events).expect("the helper reads it");
    let refused = open_under(OfficeKind::Word, &events, Limits::INLINE).err();
    assert_eq!(refused, Some(OfficeError::TooMuch));
    assert!(refused.is_some_and(OfficeError::is_budget));

    let cells = xlsx(
        &(1..=1_000)
            .map(|row| format!(r#"<row r="{row}">{}</row>"#, "<c/>".repeat(51)))
            .collect::<String>(),
    );
    open(OfficeKind::Workbook, &cells).expect("the helper reads it");
    assert_eq!(
        open_under(OfficeKind::Workbook, &cells, Limits::INLINE).err(),
        Some(OfficeError::CellLimit)
    );

    let large = vec![0; 2 * 1024 * 1024 + 1];
    assert_eq!(
        open_under(OfficeKind::Word, &large, Limits::INLINE).err(),
        Some(OfficeError::TooLarge)
    );
}

#[test]
fn what_one_document_yields_is_bounded() {
    // A paragraph keeps 128 KiB.
    let long = open(OfficeKind::Word, &docx(&paragraph(&"p".repeat(200 * 1024)))).expect("opens");
    assert!(long.outline.truncated);
    assert!(matches!(&blocks(&long, 0)[..], [Block::Paragraph(text)] if text.len() == 131_072));

    // A page closes at 32 KiB of text: two tables of one row, 20 KiB each, are two pages.
    let full = format!("<w:tc>{}</w:tc>", paragraph(&"t".repeat(1024))).repeat(20);
    let two = format!("<w:tbl><w:tr>{full}</w:tr></w:tbl>").repeat(2);
    let paged = open(OfficeKind::Word, &docx(&two)).expect("opens");
    assert_eq!(paged.outline.sections[0].pages, 2);

    // A table keeps 64 columns of 1 KiB a cell, in pieces of 50 rows.
    let cell = format!("<w:tc>{}</w:tc>", paragraph(&"c".repeat(2_000)));
    let wide = format!("<w:tr>{cell}{}</w:tr>", "<w:tc/>".repeat(69));
    let rows = format!("{wide}{}", "<w:tr><w:tc/></w:tr>".repeat(119));
    let table = open(OfficeKind::Word, &docx(&format!("<w:tbl>{rows}</w:tbl>"))).expect("opens");
    assert!(table.outline.truncated);
    let pieces = blocks(&table, 0);
    assert_eq!(
        pieces
            .iter()
            .map(|block| match block {
                Block::Table(rows) => rows.len(),
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>(),
        [50, 50, 20]
    );
    let Block::Table(first) = &pieces[0] else {
        panic!("a table");
    };
    assert_eq!((first[0].len(), first[0][0].len()), (64, 1024));

    let shape_run = |value: &str| format!("<a:p><a:r><a:t>{value}</a:t></a:r></a:p>");
    // A slide keeps 500 blocks.
    let crowded = format!("<p:sld>{}</p:sld>", shape_run("line").repeat(600));
    let deck = open(OfficeKind::Presentation, &pptx(1, &crowded)).expect("opens");
    assert!(deck.outline.truncated);
    assert_eq!(blocks(&deck, 0).len(), 500);

    // A slide title and a sheet name keep 200 bytes.
    let titled = format!(
        r#"<p:sld><p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody>{}</p:txBody></p:sp></p:sld>"#,
        shape_run(&"h".repeat(300))
    );
    let deck = open(OfficeKind::Presentation, &pptx(1, &titled)).expect("opens");
    assert_eq!(deck.outline.sections[0].title.len(), 200);
    let workbook = format!(
        r#"<workbook><sheets><sheet name="{}" sheetId="1" r:id="rId1"/></sheets></workbook>"#,
        "n".repeat(300)
    );
    let sheet_rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let named = open(
        OfficeKind::Workbook,
        &package(&[
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", sheet_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", b"<worksheet/>"),
        ]),
    )
    .expect("opens");
    assert_eq!(named.outline.sections[0].title.len(), 200);

    // Slides stop once 4 MiB of text has been kept.
    let heavy = format!("<p:sld>{}</p:sld>", shape_run(&"x".repeat(100 * 1024)));
    let deck = open(OfficeKind::Presentation, &pptx(50, &heavy)).expect("opens");
    assert!(deck.outline.truncated);
    assert_eq!(deck.outline.sections.len(), 41);
}

#[test]
fn a_helper_open_stops_at_two_million_cells() {
    // 2,001 rows of 1,000 empty cells: one row past the budget.
    let cells = "<c/>".repeat(1_000);
    let rows = (1..=2_001)
        .map(|row| format!(r#"<row r="{row}">{cells}</row>"#))
        .collect::<String>();
    assert_eq!(
        refusal(
            OfficeKind::Workbook,
            &xlsx_with(&rows, &[("noise", &noise(64 * 1024))])
        ),
        OfficeError::CellLimit
    );
}

/// `parts` beside `noise` bytes that do not compress, which is what lets a package expand past
/// the ratio's floor and so reach the budgets in bytes.
fn padded(noise_bytes: usize, parts: &[(&str, &[u8])]) -> Vec<u8> {
    let padding = noise(noise_bytes);
    let mut parts = parts.to_vec();
    parts.push(("noise", &padding));
    package(&parts)
}

/// A presentation that lists one slide of `slide_bytes` bytes `times` times.
fn repeated_slide(times: usize, slide_bytes: usize) -> Vec<u8> {
    let list = r#"<p:sldId id="256" r:id="rId1"/>"#.repeat(times);
    let presentation = format!("<p:presentation><p:sldIdLst>{list}</p:sldIdLst></p:presentation>");
    let rels = rels(&[("rId1", "slide", "slides/slide1.xml")]);
    let slide = format!("<p:sld>{}</p:sld>", " ".repeat(slide_bytes));
    padded(
        400 * 1024,
        &[
            ("ppt/presentation.xml", presentation.as_bytes()),
            ("ppt/_rels/presentation.xml.rels", rels.as_bytes()),
            ("ppt/slides/slide1.xml", slide.as_bytes()),
        ],
    )
}

/// A workbook that lists one sheet of `sheet_bytes` bytes `times` times.
fn repeated_sheet(times: usize, sheet_bytes: usize) -> Vec<u8> {
    let sheets = r#"<sheet name="S" sheetId="1" r:id="rId1"/>"#.repeat(times);
    let workbook = format!("<workbook><sheets>{sheets}</sheets></workbook>");
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let sheet = format!("<worksheet>{}</worksheet>", " ".repeat(sheet_bytes));
    padded(
        800 * 1024,
        &[
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
        ],
    )
}

fn word_with_styles(styles_bytes: usize) -> Vec<u8> {
    let styles = " ".repeat(styles_bytes);
    padded(
        100 * 1024,
        &[
            ("word/styles.xml", styles.as_bytes()),
            ("word/document.xml", b"<w:document/>"),
        ],
    )
}

/// Paragraphs `gap` bytes apart: how many of them are read says where the body was cut.
fn spread_paragraphs(gap: usize) -> Vec<u8> {
    docx(&format!("{}{}", paragraph("n"), " ".repeat(gap)).repeat(7))
}

const MIB: usize = 1024 * 1024;

#[test]
fn a_helper_open_is_bounded_in_bytes() {
    let large = vec![0; 50 * MIB + 1];
    assert_eq!(refusal(OfficeKind::Word, &large), OfficeError::TooLarge);
    // One part: 8 MiB, or 64 MiB for a sheet.
    assert_eq!(
        refusal(OfficeKind::Word, &word_with_styles(9 * MIB)),
        OfficeError::Expanded
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &repeated_sheet(1, 65 * MIB)),
        OfficeError::Expanded
    );
    // Every part together: 50 MiB, or 128 MiB for a workbook.
    open(OfficeKind::Presentation, &repeated_slide(6, 15 * MIB / 2)).expect("45 MiB");
    assert_eq!(
        refusal(OfficeKind::Presentation, &repeated_slide(7, 15 * MIB / 2)),
        OfficeError::Expanded
    );
    assert_eq!(
        refusal(OfficeKind::Workbook, &repeated_sheet(3, 45 * MIB)),
        OfficeError::Expanded
    );
    // A Word body is cut at 4 MiB.
    let cut = open(OfficeKind::Word, &spread_paragraphs(3 * MIB / 2)).expect("opens");
    assert!(cut.outline.truncated);
    assert_eq!(blocks(&cut, 0).len(), 3);
}

#[test]
fn an_in_process_open_is_bounded_in_bytes() {
    let inline = |kind, bytes: &[u8]| open_under(kind, bytes, Limits::INLINE);
    let refused = |kind, bytes: &[u8]| inline(kind, bytes).err();
    // One part: 2 MiB, or 4 MiB for a sheet.
    assert_eq!(
        refused(OfficeKind::Word, &word_with_styles(3 * MIB)),
        Some(OfficeError::Expanded)
    );
    assert_eq!(
        refused(OfficeKind::Workbook, &repeated_sheet(1, 5 * MIB)),
        Some(OfficeError::Expanded)
    );
    // Every part together: 8 MiB.
    inline(OfficeKind::Presentation, &repeated_slide(4, 15 * MIB / 8)).expect("7.5 MiB");
    assert_eq!(
        refused(OfficeKind::Presentation, &repeated_slide(5, 15 * MIB / 8)),
        Some(OfficeError::Expanded)
    );
    assert_eq!(
        refused(OfficeKind::Workbook, &repeated_sheet(3, 3 * MIB)),
        Some(OfficeError::Expanded)
    );
    // A Word body is cut at 1 MiB.
    let cut = inline(OfficeKind::Word, &spread_paragraphs(3 * MIB / 8)).expect("opens");
    assert!(cut.outline.truncated);
    assert_eq!(blocks(&cut, 0).len(), 3);
}

#[test]
fn a_helper_open_stops_at_twenty_million_events() {
    // Ten million empty elements are twenty million events; the workbook part adds its own.
    let sheet = "<a/>".repeat(10_000_000);
    let workbook =
        r#"<workbook><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let sheet = format!("<worksheet>{sheet}</worksheet>");
    let bytes = padded(
        300 * 1024,
        &[
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet.as_bytes()),
        ],
    );
    assert_eq!(refusal(OfficeKind::Workbook, &bytes), OfficeError::TooMuch);
}

#[test]
fn a_stopped_open_does_no_work() {
    let bytes = docx(&paragraph("x").repeat(10_000));
    let stopped = Stop::after(Duration::ZERO);
    assert_eq!(
        Document::open(OfficeKind::Word, &bytes, Limits::HELPER, &stopped).err(),
        Some(OfficeError::Stopped)
    );
}

/// Every truncation and byte flip of the fixtures ends in a document or an error: no panic.
#[test]
fn damaged_fixtures_never_panic() {
    for (kind, bytes) in [
        (OfficeKind::Word, DOCX),
        (OfficeKind::Workbook, XLSX),
        (OfficeKind::Presentation, PPTX),
    ] {
        for end in (0..bytes.len()).step_by(7) {
            let _ = open(kind, &bytes[..end]);
        }
        for at in (0..bytes.len()).step_by(3) {
            let mut flipped = bytes.to_vec();
            flipped[at] ^= 0x5a;
            let _ = open(kind, &flipped);
        }
    }
}

/// The same for the XML itself, where a flip survives to the reader instead of failing a CRC.
#[test]
fn damaged_xml_never_panics() {
    let row = r#"<row r="1"><c r="A1" t="inlineStr"><is><t>a&amp;b</t></is></c></row>"#;
    let slide = "<p:sld><p:sp><p:nvPr><p:ph type=\"title\"/></p:nvPr><a:p><a:r><a:t>t</a:t></a:r></a:p></p:sp></p:sld>";
    let body = "<w:tbl><w:tr><w:tc><w:p><w:pPr><w:numPr><w:ilvl w:val=\"1\"/></w:numPr></w:pPr><w:r><w:t>é&#x41;</w:t><w:br/></w:r></w:p></w:tc></w:tr></w:tbl>";
    let mutate = |xml: &str, check: &dyn Fn(&str)| {
        for (at, _) in xml.char_indices() {
            check(&xml[..at]);
            for inserted in ["<", ">", "&", "/", "\"", "</w:tbl>", "<!DOCTYPE x>"] {
                let mut changed = xml.to_owned();
                changed.insert_str(at, inserted);
                check(&changed);
            }
        }
    };
    mutate(body, &|xml| {
        let _ = open(OfficeKind::Word, &docx(xml));
    });
    mutate(row, &|xml| {
        let _ = open(OfficeKind::Workbook, &xlsx(xml));
    });
    mutate(slide, &|xml| {
        let _ = open(OfficeKind::Presentation, &pptx(1, xml));
    });
}

/// The peak resident size, which Linux lets a process reset.
#[cfg(target_os = "linux")]
fn peak_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .expect("status")
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|value| value.split_whitespace().next()?.parse().ok())
        .expect("VmHWM")
}

#[cfg(target_os = "linux")]
#[test]
fn a_bomb_is_refused_without_allocating_what_it_claims() {
    // The peak is the process's, so the opens run in a process of their own: this test again.
    const CHILD: &str = "T3_UI_OFFICE_BOMB_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let module = module_path!().split_once("::").expect("in a crate").1;
        let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "--nocapture"])
            .arg(format!(
                "{module}::a_bomb_is_refused_without_allocating_what_it_claims"
            ))
            .env(CHILD, "1")
            .output()
            .expect("child runs");
        let printed = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && printed.contains("1 passed"),
            "{printed}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    // 512 MiB of sheet in half a megabyte, deflated as it is made so that the test never holds it.
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    let workbook =
        r#"<workbook><sheets><sheet name="S" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    for (name, text) in [
        ("xl/workbook.xml", workbook),
        ("xl/_rels/workbook.xml.rels", &rels),
    ] {
        zip.start_file(name, options).expect("entry");
        zip.write_all(text.as_bytes()).expect("part");
    }
    zip.start_file("xl/worksheets/sheet1.xml", options)
        .expect("entry");
    let chunk = vec![b' '; 1024 * 1024];
    for _ in 0..512 {
        zip.write_all(&chunk).expect("part");
    }
    let bytes = zip.finish().expect("package").into_inner();
    assert!(bytes.len() < 1024 * 1024);
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak");
    let before = peak_kib();
    let helper = refusal(OfficeKind::Workbook, &bytes);
    let after_helper = peak_kib() - before;
    std::fs::write("/proc/self/clear_refs", "5").expect("reset the peak");
    let before = peak_kib();
    let inline = open_under(OfficeKind::Workbook, &bytes, Limits::INLINE).err();
    let after_inline = peak_kib() - before;
    eprintln!("PROBE office bomb: helper grew {after_helper} KiB, inline {after_inline} KiB");
    assert_eq!(helper, OfficeError::Expanded);
    assert_eq!(inline, Some(OfficeError::Expanded));
    // The ratio allows 200 times the file and at least 8 MiB.
    assert!(after_helper < 256 * 1024, "{after_helper} KiB");
    assert!(after_inline < 32 * 1024, "{after_inline} KiB");
}

/// A package whose parts are deflate streams padded with that many empty stored blocks: 5 bytes
/// each, nothing out, and read through again every time the part is.
fn padded_package(parts: &[(&str, &[u8], usize)]) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        !bytes.iter().fold(!0_u32, |crc, byte| {
            (0..8).fold(crc ^ u32::from(*byte), |crc, _| {
                (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg())
            })
        })
    }
    fn u16s(into: &mut Vec<u8>, values: &[usize]) {
        for value in values {
            into.extend(u16::try_from(*value).expect("u16").to_le_bytes());
        }
    }
    fn u32s(into: &mut Vec<u8>, values: &[usize]) {
        for value in values {
            into.extend(u32::try_from(*value).expect("u32").to_le_bytes());
        }
    }
    let (mut body, mut central) = (Vec::new(), Vec::new());
    for (name, data, padding) in parts {
        let mut stream = [0, 0, 0, 0xff, 0xff].repeat(*padding);
        // The final block holds the part, stored.
        let length = u16::try_from(data.len()).expect("one block");
        stream.push(1);
        stream.extend(length.to_le_bytes());
        stream.extend((!length).to_le_bytes());
        stream.extend_from_slice(data);
        let sizes = [crc32(data) as usize, stream.len(), data.len()];
        let offset = body.len();
        u32s(&mut body, &[0x0403_4b50]);
        u16s(&mut body, &[20, 0, 8, 0, 0]);
        u32s(&mut body, &sizes);
        u16s(&mut body, &[name.len(), 0]);
        body.extend(name.as_bytes());
        body.extend(stream);
        u32s(&mut central, &[0x0201_4b50]);
        u16s(&mut central, &[20, 20, 0, 8, 0, 0]);
        u32s(&mut central, &sizes);
        u16s(&mut central, &[name.len(), 0, 0, 0, 0]);
        u32s(&mut central, &[0, offset]);
        central.extend(name.as_bytes());
    }
    let (offset, size) = (body.len(), central.len());
    body.extend(central);
    u32s(&mut body, &[0x0605_4b50]);
    u16s(&mut body, &[0, 0, parts.len(), parts.len()]);
    u32s(&mut body, &[size, offset]);
    u16s(&mut body, &[0]);
    body
}

/// A presentation naming one slide part `ids` times, that part padded to 5 x `padding` bytes.
fn padded_pptx(ids: usize, padding: usize) -> Vec<u8> {
    let list = r#"<p:sldId r:id="rId1"/>"#.repeat(ids);
    let presentation = format!("<p:presentation><p:sldIdLst>{list}</p:sldIdLst></p:presentation>");
    let rels = rels(&[("rId1", "slide", "slides/slide1.xml")]);
    padded_package(&[
        ("ppt/presentation.xml", presentation.as_bytes(), 0),
        ("ppt/_rels/presentation.xml.rels", rels.as_bytes(), 0),
        ("ppt/slides/slide1.xml", b"<p:sld/>", padding),
    ])
}

#[test]
fn a_part_named_again_and_again_is_charged_for_every_read() {
    for limits in [Limits::INLINE, Limits::HELPER] {
        let opened = |bytes: &[u8]| {
            open_under(OfficeKind::Presentation, bytes, limits).map(|d| d.outline.sections.len())
        };
        // A 100 kB part: ten reads fit under the 1 MiB floor, eleven do not.
        assert_eq!(opened(&padded_pptx(10, 20_000)), Ok(10));
        assert_eq!(opened(&padded_pptx(11, 20_000)), Err(OfficeError::TooMuch));
        // A 1.5 MB part: past the floor the budget is twice the file.
        assert_eq!(opened(&padded_pptx(1, 300_000)), Ok(1));
        assert_eq!(opened(&padded_pptx(3, 300_000)), Err(OfficeError::TooMuch));
        // The review's shape: every one of 500 slides.
        assert_eq!(opened(&padded_pptx(500, 60_000)), Err(OfficeError::TooMuch));
    }
    let sheets = (0..100)
        .map(|n| format!(r#"<sheet name="S{n}" r:id="rId1"/>"#))
        .collect::<String>();
    let workbook = format!("<workbook><sheets>{sheets}</sheets></workbook>");
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let bytes = padded_package(&[
        ("xl/workbook.xml", workbook.as_bytes(), 0),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes(), 0),
        ("xl/worksheets/sheet1.xml", b"<worksheet/>", 60_000),
    ]);
    assert_eq!(
        open(OfficeKind::Workbook, &bytes).map(|_| ()),
        Err(OfficeError::TooMuch)
    );
}

/// The reader's bounds on a page are what the host takes from a helper, so a document that
/// presses each of them still crosses.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn the_largest_pages_the_reader_makes_cross_the_helper_wire() {
    use super::super::wire;

    let text = |bytes: usize| "t".repeat(bytes);
    let cell = format!("<w:tc>{}</w:tc>", paragraph(&text(1100)));
    let row = format!("<w:tr>{}</w:tr>", cell.repeat(64));
    let word = docx(&format!(
        "{}{}<w:tbl>{}</w:tbl>{}",
        paragraph("a").repeat(61),
        paragraph(&text(200_000)),
        row.repeat(51),
        paragraph("after").repeat(2),
    ));
    let shape = |kind: &str, body: &str| {
        format!(r#"<p:sp><p:ph type="{kind}"/><a:p><a:r><a:t>{body}</a:t></a:r></a:p></p:sp>"#)
    };
    let slide = format!(
        "<p:sld>{}{}</p:sld>",
        shape("title", &text(600)),
        shape("body", "item").repeat(130)
    );
    let cells = (1..=100)
        .map(|row| {
            let cells = format!(r#"<c t="str"><v>{}</v></c>"#, text(300)).repeat(60);
            format!(r#"<row r="{row}">{cells}</row>"#)
        })
        .collect::<String>();
    let sheets = (0..100)
        .map(|_| format!(r#"<sheet name="{}" r:id="rId1"/>"#, text(300)))
        .collect::<String>();
    let workbook = format!("<workbook><sheets>{sheets}</sheets></workbook>");
    let rels = rels(&[("rId1", "worksheet", "worksheets/sheet1.xml")]);
    let long = format!(
        r#"<worksheet><sheetData><row><c t="str"><v>{}</v></c></row></sheetData></worksheet>"#,
        text(5000)
    );
    let one_sheet_each = package(&[
        ("xl/workbook.xml", workbook.as_bytes()),
        ("xl/_rels/workbook.xml.rels", rels.as_bytes()),
        ("xl/worksheets/sheet1.xml", long.as_bytes()),
    ]);
    for (kind, bytes) in [
        (OfficeKind::Word, word),
        (OfficeKind::Presentation, pptx(500, &slide)),
        (OfficeKind::Workbook, xlsx(&cells)),
        (OfficeKind::Workbook, one_sheet_each),
    ] {
        let document = open(kind, &bytes).expect("opens");
        let outline = &document.outline;
        assert_eq!(
            wire::read_outline_reply(&wire::outline_reply(Ok(outline))),
            Some(Ok(outline.clone())),
            "{kind:?}"
        );
        for (section, info) in outline.sections.iter().enumerate().take(3) {
            for page in 0..info.pages {
                for column in 0..info.columns.div_ceil(COLUMN_PAGE).max(1) {
                    let part = document.part(section, page, column).expect("a page");
                    assert_eq!(
                        wire::read_part_reply(&wire::part_reply(Ok(part.clone()))),
                        Some(part),
                        "{kind:?} {section} {page} {column}"
                    );
                }
            }
        }
    }
}
