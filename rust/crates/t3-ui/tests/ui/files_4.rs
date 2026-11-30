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
fn a_pdf_renders_one_page_at_a_time() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<PdfCase>());
        app.wait_for("text:1 / 2 pages").expect("page count");
        app.wait_for("role:image[pages.pdf, page 1]")
            .expect("rendered first page");
        app.press("role:button[Next page]").expect("next page");
        app.wait_for("text:2 / 2 pages").expect("second page");
        app.wait_for("role:image[pages.pdf, page 2]")
            .expect("rendered second page");
        app.press("role:button[Previous page]").expect("back");
        app.wait_for("role:image[pages.pdf, page 1]")
            .expect("first page again");
    }
}

#[test]
fn a_pdf_without_a_helper_is_refused() {
    let mut app = start_root(DESKTOP, Root::of::<InlinePdfCase>());
    app.wait_for("text:No preview for this file")
        .expect("refusal");
    app.wait_for("text:/PDFs can't be previewed here/")
        .expect("reason");
    assert_eq!(
        app.screen()
            .count("role:image[pages.pdf, page 1]")
            .expect("images"),
        0
    );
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
    let mut app = start_root(DESKTOP, Root::of::<DamagedPdfCase>());
    app.wait_for("text:No preview for this file")
        .expect("pdf fallback");
    app.wait_for("text:/Unable to open PDF./")
        .expect("pdf reason");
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
    app.wait_for("role:image[sent.pdf, page 1]").expect("pdf");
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
