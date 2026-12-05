//! PDF, office and Mermaid files through the Files panel and the attachment viewer.

use std::rc::Rc;

use crate::files_1::FakeFiles;
use crate::files_2::{
    FakeViewer, Setup, contents, start_root, surface_fixture, surface_fixture_with_attachment,
};
use crate::files_3::asset_case;
use crate::support::{DESKTOP, PHONE};
use futures::FutureExt as _;
use nsh_core::prelude::*;
use nsh_engine::Root;
use t3_client::workspace::project_files::assets::AssetReadError;
use t3_platform::isolated::{Launcher, Slots};
use t3_ui::screens::panel::{file_formats::PreviewHelper, files_tree::FilesRuntime};

const DOCX: &[u8] = include_bytes!("../fixtures/preview/report.docx");
const XLSX: &[u8] = include_bytes!("../fixtures/preview/book.xlsx");
const PPTX: &[u8] = include_bytes!("../fixtures/preview/deck.pptx");
const PDF: &[u8] = include_bytes!("../fixtures/preview/pages.pdf");

const ENTRY: &str = "T3_UI_TEST_UI_PREVIEW_HELPER";

/// Not a test of its own: [`helper`] starts this binary on it, and it serves requests the way a
/// shell's `main` does. An ordinary run returns.
#[test]
fn serve_as_the_ui_preview_helper() {
    if std::env::var_os(ENTRY).is_some() {
        std::process::exit(t3_ui::screens::panel::file_formats::serve_preview_helper());
    }
}

fn helper() -> PreviewHelper {
    PreviewHelper(
        Launcher::current_exe([
            "--exact",
            "files_4::serve_as_the_ui_preview_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .expect("this test binary")
        .env(ENTRY, "1")
        .slots(Slots::new(2)),
    )
}

/// A helper that cannot start, as in an executable that does not answer helper starts.
fn no_helper() -> PreviewHelper {
    PreviewHelper(
        Launcher::new("/nonexistent/t3-preview-helper", Vec::<String>::new()).slots(Slots::new(1)),
    )
}

fn isolated(setup: Setup) -> impl IntoElement {
    provide_context(helper());
    surface_fixture(setup)
}

fn inline(setup: Setup) -> impl IntoElement {
    provide_context(no_helper());
    surface_fixture(setup)
}

macro_rules! case {
    ($name:ident, $host:ident, $path:literal, $bytes:expr) => {
        #[component]
        fn $name() -> impl IntoElement {
            $host(asset_case($path, $bytes.to_vec()))
        }
    };
}

case!(DocxCase, isolated, "report.docx", DOCX);
case!(XlsxCase, isolated, "book.xlsx", XLSX);
case!(PptxCase, isolated, "deck.pptx", PPTX);
case!(PdfCase, isolated, "pages.pdf", PDF);
case!(InlineDocxCase, inline, "report.docx", DOCX);
case!(InlinePdfCase, inline, "pages.pdf", PDF);
case!(
    DamagedDocxCase,
    isolated,
    "broken.docx",
    b"PK\x03\x04 not a package"
);
case!(
    DamagedPdfCase,
    isolated,
    "broken.pdf",
    b"%PDF-1.7 and nothing else"
);
case!(OpenDocumentCase, isolated, "notes.odt", b"PK\x03\x04");

#[test]
fn a_word_document_shows_its_text_lists_and_tables() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<DocxCase>());
        app.wait_for("text:Quarterly report").expect("heading");
        app.wait_for("text:Revenue grew in R&D and sales.")
            .expect("paragraph with an entity");
        assert!(app.screen().shows("North region"), "list item");
        assert!(app.screen().shows("Coastal offices"), "nested list item");
        assert!(app.screen().shows("Region"), "table header");
        assert!(app.screen().shows("12"), "table cell");
        assert!(!app.screen().shows("deleted words"), "tracked deletion");
        assert!(!app.screen().shows("HIDDEN FIELD"), "field code");
        assert!(
            app.screen()
                .shows("Text and tables only. Layout, images and embedded objects are not shown.")
        );
    }
}

#[test]
fn a_workbook_pages_its_sheets_and_rows() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<XlsxCase>());
        app.wait_for("text:Sheet 1 of 2 · 3 rows · 2 columns")
            .expect("first sheet");
        app.wait_for("text:Region").expect("shared string");
        assert!(app.screen().shows("North"), "rich text without phonetics");
        assert!(!app.screen().shows("phonetic"));
        assert!(app.screen().shows("12.5"), "number");
        assert!(app.screen().shows("2025-01-01"), "date format");
        assert!(app.screen().shows("TRUE"), "boolean");
        app.press("role:button[Long]").expect("second sheet");
        app.wait_for("text:Sheet 2 of 2 · 250 rows · 1 column")
            .expect("second sheet status");
        app.wait_for("text:entry 1").expect("first row page");
        app.wait_for("text:Rows 1–100 of 250").expect("row page");
        app.press("role:button[Next rows]").expect("next rows");
        app.wait_for("text:Rows 101–200 of 250")
            .expect("second page");
        app.wait_for("text:entry 101").expect("second page rows");
        app.press("role:button[Next rows]").expect("last rows");
        app.wait_for("text:Rows 201–250 of 250").expect("last page");
        app.press("role:button[Previous rows]").expect("back");
        app.wait_for("text:Rows 101–200 of 250")
            .expect("second page again");
    }
}

#[test]
fn a_presentation_outlines_one_slide_at_a_time() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<PptxCase>());
        app.wait_for("text:Slide 1 of 2").expect("slide count");
        app.wait_for("text:Launch plan")
            .expect("title of the first listed slide");
        assert!(app.screen().shows("Ship the preview"));
        assert!(app.screen().shows("Measure it"));
        assert!(!app.screen().shows("Owners"), "one slide at a time");
        app.press("role:button[Next slide]").expect("next slide");
        app.wait_for("text:Slide 2 of 2").expect("second slide");
        app.wait_for("text:Ada").expect("slide table");
        app.press("role:button[Previous slide]").expect("back");
        app.wait_for("text:Slide 1 of 2")
            .expect("first slide again");
    }
}

#[test]
fn a_pdf_scrolls_through_its_pages_in_one_column() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<PdfCase>());
        app.wait_for("text:1 / 2 pages").expect("page count");
        // Both pages are near the top of the column, so both are drawn.
        app.wait_for("role:image[Page 1]").expect("first page");
        app.wait_for("role:image[Page 2]").expect("second page");
        app.wait_for("label:pages.pdf")
            .expect("the column is named for the file");
        app.press("role:button[Next page]").expect("next page");
        app.wait_for("text:2 / 2 pages")
            .expect("scrolled to the second page");
        app.press("role:button[Previous page]").expect("back");
        app.wait_for("text:1 / 2 pages").expect("first page again");
        app.scroll("id:pdf-pages", px(2000.0)).expect("scroll down");
        app.wait_for("text:2 / 2 pages")
            .expect("scrolling moves the page count");
    }
}

/// The PDF toolbar's zoom text.
fn zoom_label(app: &nsh_testing::Headless) -> String {
    app.screen()
        .texts()
        .into_iter()
        .find(|text| *text == "Fit width" || text.ends_with('%'))
        .expect("zoom label")
        .to_owned()
}

/// Presses `button` and waits for the zoom text to change, as a reader sees each step.
fn step_zoom(app: &mut nsh_testing::Headless, button: &str) -> String {
    let before = zoom_label(app);
    app.press(button).expect("zoom button");
    for _ in 0..50 {
        let now = zoom_label(app);
        if now != before {
            return now;
        }
        app.wait(std::time::Duration::from_millis(20))
            .expect("wait");
    }
    before
}

#[test]
fn a_pdf_zooms_a_quarter_at_a_time_between_a_quarter_and_three_times() {
    let mut app = start_root(DESKTOP, Root::of::<PdfCase>());
    app.wait_for("role:image[Page 1]").expect("first page");
    app.wait_for("text:Fit width")
        .expect("fits the width at first");
    let disabled = |app: &mut nsh_testing::Headless, button: &str| {
        app.press(button)
            .expect_err("a disabled button")
            .contains("is disabled")
    };
    // The page is narrow, so fitting the width shows it past the largest zoom (as TS does):
    // there is no zooming in from there, and zooming out steps down from it.
    assert!(disabled(&mut app, "role:button[Zoom in]"));
    let mut labels = Vec::new();
    while labels.last().map(String::as_str) != Some("25%") && labels.len() < 30 {
        labels.push(step_zoom(&mut app, "role:button[Zoom out]"));
    }
    assert_eq!(labels[..2], ["519%", "494%"], "{labels:?}");
    assert_eq!(labels.last().map(String::as_str), Some("25%"), "{labels:?}");
    assert!(disabled(&mut app, "role:button[Zoom out]"));
    let mut labels = Vec::new();
    while labels.last().map(String::as_str) != Some("300%") && labels.len() < 30 {
        labels.push(step_zoom(&mut app, "role:button[Zoom in]"));
    }
    assert_eq!(
        labels,
        [
            "50%", "75%", "100%", "125%", "150%", "175%", "200%", "225%", "250%", "275%", "300%"
        ]
    );
    assert!(disabled(&mut app, "role:button[Zoom in]"));
    assert_eq!(step_zoom(&mut app, "role:button[Zoom out]"), "275%");
    assert_eq!(step_zoom(&mut app, "role:button[Fit width]"), "Fit width");
}

#[test]
fn find_in_a_pdf_counts_matching_pages_and_goes_to_them() {
    let mut app = start_root(DESKTOP, Root::of::<PdfCase>());
    app.wait_for("role:image[Page 1]").expect("first page");
    app.type_text("label:Find in PDF", "SECOND   page")
        .expect("query");
    app.wait_for("text:1/1").expect("one matching page");
    app.wait_for("text:2 / 2 pages").expect("went to the match");
    app.press("role:button[Next matching page]")
        .expect("next match");
    app.wait_for("text:1/1").expect("still the one match");
    app.clear("label:Find in PDF").expect("clear");
    app.type_text("label:Find in PDF", "page").expect("query");
    app.wait_for("text:1/2").expect("both pages match");
    app.press("role:button[Next matching page]")
        .expect("next match");
    app.wait_for("text:2/2").expect("the second match");
    app.wait_for("text:2 / 2 pages")
        .expect("on the second page");
    app.press("role:button[Next matching page]").expect("wraps");
    app.wait_for("text:1/2").expect("back to the first match");
    app.wait_for("text:1 / 2 pages").expect("on the first page");
    app.clear("label:Find in PDF").expect("clear");
    app.type_text("label:Find in PDF", "absent").expect("query");
    app.wait_for("text:0/0").expect("no match");
}

#[test]
fn ctrl_f_in_a_pdf_goes_to_its_find_field() {
    // Linux: the simulated backend whose keys reach the focused view.
    let mut config = nsh_engine::EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..nsh_engine::EngineConfig::new(Root::of::<PdfCase>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    let mut app = nsh_testing::Headless::start(config).expect("starts");
    app.wait_for("role:image[Page 1]").expect("first page");
    // From the find field, Tab goes on to the page column.
    app.type_text("label:Find in PDF", "")
        .expect("focus the field");
    app.press_key("tab").expect("to the column");
    app.press_keys(&["y"]).expect("type");
    assert_eq!(app.screen().input_text("label:Find in PDF"), Ok(Some("")));
    app.press_key("ctrl+f").expect("find");
    app.press_keys(&["x"]).expect("type");
    assert_eq!(app.screen().input_text("label:Find in PDF"), Ok(Some("x")));
}

#[test]
fn a_pdf_without_a_helper_is_refused() {
    let mut app = start_root(DESKTOP, Root::of::<InlinePdfCase>());
    app.wait_for("text:No preview for this file")
        .expect("refusal");
    app.wait_for("text:/PDFs can't be previewed here/")
        .expect("reason");
    assert_eq!(app.screen().count("role:image[Page 1]").expect("images"), 0);
}

/// No helper at all, as in a browser or on a phone, over a file that would fail to download.
#[component]
fn NoPdfRasterizerCase() -> impl IntoElement {
    let mut setup = asset_case("pages.pdf", PDF.to_vec());
    setup.viewer.asset_loader = Some(Rc::new(|_| {
        async { Err(AssetReadError::Unavailable) }.boxed_local()
    }));
    surface_fixture(setup)
}

#[test]
fn a_pdf_that_cannot_be_drawn_here_is_refused_without_downloading_it() {
    let mut app = start_root(DESKTOP, Root::of::<NoPdfRasterizerCase>());
    // Not the load failure the download would have ended in.
    app.wait_for("text:/PDFs can't be previewed here/")
        .expect("reason");
}

#[test]
fn a_small_word_document_previews_without_a_helper() {
    let mut app = start_root(DESKTOP, Root::of::<InlineDocxCase>());
    app.wait_for("text:Quarterly report").expect("heading");
}

#[test]
fn damaged_documents_say_why() {
    let mut app = start_root(DESKTOP, Root::of::<DamagedDocxCase>());
    app.wait_for("text:No preview for this file")
        .expect("docx fallback");
    app.wait_for("text:/This file is damaged, encrypted, or not a valid Office document./")
        .expect("docx reason");
    drop(app);
    // TS PdfViewer: a document that does not open is a failure with Try again.
    let mut app = start_root(DESKTOP, Root::of::<DamagedPdfCase>());
    app.wait_for("text:/Unable to open PDF./")
        .expect("pdf reason");
    app.wait_for("role:alert").expect("announced");
    app.wait_for("role:button[Try again]").expect("retry");
}

/// A file whose first read fails and whose next reads succeed.
#[component]
fn FlakyPdfCase() -> impl IntoElement {
    let mut setup = asset_case("pages.pdf", PDF.to_vec());
    let reads = Rc::new(std::cell::Cell::new(0));
    setup.viewer.asset_loader = Some(Rc::new(move |_| {
        reads.set(reads.get() + 1);
        let first = reads.get() == 1;
        async move {
            if first {
                Err(AssetReadError::Unavailable)
            } else {
                Ok(PDF.to_vec())
            }
        }
        .boxed_local()
    }));
    isolated(setup)
}

#[test]
fn a_pdf_that_failed_to_load_reads_it_again_on_try_again() {
    let mut app = start_root(DESKTOP, Root::of::<FlakyPdfCase>());
    app.wait_for("text:The file could not be loaded.")
        .expect("failure");
    app.press("role:button[Try again]").expect("retry");
    app.wait_for("text:1 / 2 pages")
        .expect("opened on the second read");
    app.wait_for("role:image[Page 1]").expect("drawn");
}

/// A minimal PDF of `boxes.len()` pages, each with that media box, its offsets in the xref.
fn pdf_with_pages(boxes: &[&str]) -> Vec<u8> {
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            (0..boxes.len())
                .map(|page| format!("{} 0 R", page + 3))
                .collect::<Vec<_>>()
                .join(" "),
            boxes.len()
        ),
    ];
    for media_box in boxes {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] >>"
        ));
    }
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (index, object) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{object}\nendobj\n", index + 1).bytes());
    }
    let xref = out.len();
    out.extend(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
            objects.len() + 1
        )
        .bytes(),
    );
    out
}

/// A PDF whose second page has a shape no page can be drawn at.
#[component]
fn BadPagePdfCase() -> impl IntoElement {
    isolated(asset_case(
        "sliver.pdf",
        pdf_with_pages(&["0 0 612 792", "0 0 100000 0.001"]),
    ))
}

#[test]
fn a_page_that_cannot_render_replaces_the_viewer_with_try_again() {
    let mut app = start_root(DESKTOP, Root::of::<BadPagePdfCase>());
    app.wait_for("text:This PDF page could not render.")
        .expect("the page's failure, for the whole viewer");
    assert_eq!(app.screen().count("role:image[Page 1]").expect("images"), 0);
    assert!(!app.screen().shows("1 / 2 pages"), "no viewer behind it");
    app.press("role:button[Try again]").expect("retry");
    // The same file fails the same way, after opening anew.
    app.wait_for("text:This PDF page could not render.")
        .expect("fails again");
}

/// The Files panel's PDF, closed and opened again by the reader.
#[component]
fn ReopenedPdfCase() -> impl IntoElement {
    let shown = signal(true);
    view()
        .flex_1()
        .child(t3_ui::ui::button::button(
            t3_ui::ui::button::ButtonContent::Label("Toggle".into()),
            t3_ui::ui::button::ButtonVariant::Ghost,
            t3_ui::ui::button::ButtonSize::Xs,
            || false,
            move || shown.update(|shown| *shown = !*shown),
        ))
        .child(when(shown, || {
            isolated(asset_case("pages.pdf", PDF.to_vec()))
        }))
}

#[test]
fn a_reopened_pdf_returns_to_the_page_and_zoom_it_was_left_at() {
    let mut app = start_root(DESKTOP, Root::of::<ReopenedPdfCase>());
    app.wait_for("role:image[Page 1]").expect("first page");
    app.press("role:button[Zoom out]").expect("zoom out");
    app.scroll("id:pdf-pages", px(2000.0)).expect("scroll down");
    app.wait_for("text:2 / 2 pages").expect("second page");
    let zoom = zoom_label(&app);
    assert_ne!(zoom, "Fit width");
    app.press("role:button[Toggle]").expect("close");
    app.wait_until("closed", std::time::Duration::from_secs(5), |screen| {
        !screen.shows("2 / 2 pages")
    })
    .expect("closed");
    app.press("role:button[Toggle]").expect("open again");
    app.wait_for("role:image[Page 2]").expect("drawn again");
    app.wait_for("text:2 / 2 pages")
        .expect("back on the second page without scrolling");
    assert_eq!(zoom_label(&app), zoom, "the zoom too");
}

#[component]
fn ResizedPdfCase() -> impl IntoElement {
    let shown = signal(true);
    let page_count = signal(3);
    let control = |label: &'static str, press: Box<dyn Fn()>| {
        nsh_base::button()
            .accessibility_label(Some(label.into()))
            .on_press(press)
            .child(text(label))
    };
    view()
        .flex_1()
        .child(control(
            "Toggle PDF",
            Box::new(move || shown.update(|shown| *shown = !*shown)),
        ))
        .child(control("Shrink PDF", Box::new(move || page_count.set(1))))
        .child(control("Grow PDF", Box::new(move || page_count.set(4))))
        .child(when(shown, move || {
            isolated(asset_case(
                "resized.pdf",
                pdf_with_pages(&vec!["0 0 612 792"; page_count.get()]),
            ))
        }))
}

#[test]
fn a_reopened_pdf_discards_remembered_page_shapes_when_the_page_count_changes() {
    let mut app = start_root(DESKTOP, Root::of::<ResizedPdfCase>());
    app.wait_for("role:image[Page 1]").expect("three-page PDF");
    app.scroll("id:pdf-pages", px(4000.0))
        .expect("scroll to the end");
    app.wait_for("text:3 / 3 pages")
        .expect("remember page three");

    app.press("role:button[Toggle PDF]").expect("close");
    app.wait_for_gone("text:3 / 3 pages", std::time::Duration::from_secs(5))
        .expect("closed");
    app.press("role:button[Shrink PDF]")
        .expect("replace with one page");
    app.press("role:button[Toggle PDF]")
        .expect("reopen shrunk PDF");
    app.wait_until(
        "page or render error",
        std::time::Duration::from_secs(5),
        |screen| screen.shows("1 / 1 pages") || screen.shows("This PDF page could not render."),
    )
    .expect("shrunk PDF finished rendering");
    assert!(
        app.screen().shows("1 / 1 pages"),
        "shrunk PDF must render without requesting the discarded pages: {:?}",
        app.screen().texts(),
    );
    app.wait_for("role:image[Page 1]")
        .expect("the only page is drawn");

    app.press("role:button[Toggle PDF]")
        .expect("close shrunk PDF");
    app.wait_for_gone("text:1 / 1 pages", std::time::Duration::from_secs(5))
        .expect("closed");
    app.press("role:button[Grow PDF]")
        .expect("replace with four pages");
    app.press("role:button[Toggle PDF]")
        .expect("reopen grown PDF");
    app.wait_for("text:1 / 4 pages")
        .expect("grown PDF opens at page one");
    app.wait_for("role:image[Page 1]")
        .expect("the first page is drawn");
}

#[test]
fn a_document_format_without_a_viewer_says_so_instead_of_nothing() {
    let mut app = start_root(DESKTOP, Root::of::<OpenDocumentCase>());
    app.wait_for("text:No preview for this file")
        .expect("fallback");
}

fn text_setup(path: &str, text: &str) -> Setup {
    let viewer = FakeViewer::default();
    viewer
        .files
        .borrow_mut()
        .insert(path.into(), contents(path, text));
    Setup {
        files: FilesRuntime(Rc::new(FakeFiles::default())),
        viewer,
        open: Some(path.into()),
    }
}

#[component]
fn MermaidCase() -> impl IntoElement {
    surface_fixture(text_setup("flow.mmd", "flowchart LR\n  Draft --> Review\n"))
}

#[test]
fn a_mermaid_file_falls_back_to_its_source() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<MermaidCase>());
        app.wait_for("text:Mermaid diagrams can't be drawn here yet. This is the source.")
            .expect("notice");
        app.wait_for("text:/Draft --> Review/").expect("source");
        for toggle in ["Show Mermaid source", "Show rendered diagram"] {
            assert_eq!(
                app.screen()
                    .count(&format!("role:button[{toggle}]"))
                    .expect("buttons"),
                0,
                "no control promises a diagram"
            );
        }
    }
}

fn attachment_setup(name: &str, mime: &str, bytes: &[u8]) -> impl IntoElement {
    provide_context(helper());
    let viewer = FakeViewer::default();
    viewer
        .assets
        .borrow_mut()
        .insert("sent".into(), bytes.to_vec());
    surface_fixture_with_attachment(
        Setup {
            files: FilesRuntime(Rc::new(FakeFiles::default())),
            viewer,
            open: None,
        },
        Some(
            serde_json::from_value(serde_json::json!({
                "type": "file",
                "id": "sent",
                "name": name,
                "mimeType": mime,
                "sizeBytes": bytes.len()
            }))
            .expect("attachment contract"),
        ),
    )
}

macro_rules! attachment_case {
    ($name:ident, $file:literal, $mime:literal, $bytes:expr) => {
        #[component]
        fn $name() -> impl IntoElement {
            attachment_setup($file, $mime, $bytes)
        }
    };
}

attachment_case!(PdfAttachment, "sent.pdf", "application/pdf", PDF);
attachment_case!(
    DocxAttachment,
    "upload",
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    DOCX
);
attachment_case!(
    XlsxAttachment,
    "sent.xlsx",
    "application/octet-stream",
    XLSX
);
attachment_case!(
    CsvAttachment,
    "sent.csv",
    "text/csv",
    b"name,qty\nBolt,10\n"
);
attachment_case!(
    MermaidAttachment,
    "sent.mmd",
    "text/plain",
    b"sequenceDiagram\n  A->>B: hi\n"
);

#[test]
fn sent_documents_preview_like_workspace_files() {
    let mut app = start_root(DESKTOP, Root::of::<PdfAttachment>());
    app.wait_for("role:image[Page 1]").expect("pdf");
    drop(app);
    let mut app = start_root(DESKTOP, Root::of::<DocxAttachment>());
    app.wait_for("text:Quarterly report")
        .expect("docx by MIME type");
    drop(app);
    let mut app = start_root(DESKTOP, Root::of::<XlsxAttachment>());
    app.wait_for("text:Sheet 1 of 2 · 3 rows · 2 columns")
        .expect("xlsx by name");
    drop(app);
    let mut app = start_root(DESKTOP, Root::of::<CsvAttachment>());
    app.wait_for("text:1 row · 2 columns").expect("csv table");
    drop(app);
    let mut app = start_root(DESKTOP, Root::of::<MermaidAttachment>());
    app.wait_for("text:/A->>B: hi/").expect("mermaid source");
}
