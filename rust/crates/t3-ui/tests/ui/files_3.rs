//! File formats through the Files panel and attachment viewer.

use std::{
    future::{Future, poll_fn},
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::PathBuf,
    pin::pin,
    rc::Rc,
};

use futures::FutureExt;

use crate::files_1::FakeFiles;
use crate::files_2::{
    FakeViewer, Setup, contents, start_root, surface_fixture, surface_fixture_with_attachment,
};
use crate::support::{DESKTOP, PHONE};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use t3_client::{
    platform::{Credentials, HttpRequest, Platform, PlatformError},
    workspace::project_files::{assets::AssetReadError, read::FileReadView, tree::Problem},
};
use t3_platform::{EphemeralSecretStore, NativeConfig, NativePlatform};
use t3_ui::screens::panel::files_tree::FilesRuntime;

fn setup(path: &str, text: &str) -> Setup {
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
fn CsvCase() -> impl IntoElement {
    surface_fixture(setup(
        "data.csv",
        "name,qty
\"Widget, large\",3
Bolt,10
",
    ))
}
#[component]
fn NotebookCase() -> impl IntoElement {
    let notebook = serde_json::json!({
        "nbformat": 4,
        "metadata": {"language_info": {"name": "python"}},
        "cells": [
            {"cell_type": "markdown", "source": "# Results\n\n[Notebook link](https://example.test/link)\n\n![Notebook image](https://example.test/image.png)\n\n<script>notebook-script</script>"},
            {"cell_type": "code", "source": "print(42)", "outputs": [{"output_type": "stream", "text": "42
"},
                {"data": {"image/png": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg=="}},
                {"data": {"image/svg+xml": "<svg onload='notebook-svg'/>", "text/plain": "SVG fallback"}},
                {"data": {"text/html": "<script>notebook-output-script</script>"}}
            ]}
        ]
    })
    .to_string();
    surface_fixture(setup("run.ipynb", &notebook))
}
#[component]
fn OldNotebookCase() -> impl IntoElement {
    surface_fixture(setup("old.ipynb", "{\"nbformat\":3,\"cells\":[]}"))
}

#[test]
fn a_csv_file_renders_as_a_table_and_toggles_to_source() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<CsvCase>());
        app.wait_for("text:2 rows · 2 columns")
            .expect("table status");
        assert!(
            app.screen().shows("Widget, large"),
            "a quoted cell keeps its delimiter"
        );
        assert!(app.screen().shows("qty"), "the first row is the header");
        app.press("role:button[Show source]").expect("source");
        app.wait_for("text:/name,qty/").expect("raw text");
        app.press("role:button[Show table]").expect("table again");
        app.wait_for("text:2 rows · 2 columns").expect("table back");
    }
}

#[test]
fn a_notebook_shows_saved_outputs_and_never_runs_code() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<NotebookCase>());
        app.wait_for("text:Saved outputs only. Code is never executed.")
            .expect("notice");
        assert!(app.screen().shows("Results"));
        app.wait_for("text:/print\\(42\\)/")
            .expect("code cell source");
        assert!(app.screen().shows("42"));
        assert!(app.screen().shows("python · 2"));
        app.wait_for("text:Notebook link")
            .expect("plain link label");
        app.wait_for("text:Notebook image")
            .expect("plain image alt text");
        app.wait_for("role:image[Cell 2 output]")
            .expect("saved raster image");
        assert!(app.screen().shows("SVG fallback"));
        assert_eq!(app.screen().count("role:link").expect("links"), 0);
        assert_eq!(
            app.screen()
                .count("role:image[Notebook image]")
                .expect("authored images"),
            0
        );
        assert!(!app.screen().shows("notebook-script"));
        assert!(!app.screen().shows("notebook-output-script"));
    }
}

#[test]
fn an_unsupported_notebook_says_why() {
    let mut app = start_root(DESKTOP, Root::of::<OldNotebookCase>());
    app.wait_for("text:Preview supports version 4 notebooks with up to 500 cells.")
        .expect("reason");
}

pub fn asset_case(path: &str, bytes: Vec<u8>) -> Setup {
    let viewer = FakeViewer::default();
    viewer
        .assets
        .borrow_mut()
        .insert(format!("/repo/{path}"), bytes);
    let read_error = serde_json::from_value(serde_json::json!({
        "_tag": "ProjectReadFileError",
        "message": "Binary file",
        "failure": "binary_file"
    }))
    .expect("contract error");
    viewer.files.borrow_mut().insert(
        path.into(),
        FileReadView {
            error: Some(Problem::server("Binary file".into())),
            read_error: Some(Rc::new(read_error)),
            ..FileReadView::default()
        },
    );
    Setup {
        files: FilesRuntime(Rc::new(FakeFiles::default())),
        viewer,
        open: Some(path.into()),
    }
}

#[component]
fn ImageCase() -> impl IntoElement {
    // A 512 × 1 PNG fits at actual size on desktop and must shrink on a phone.
    surface_fixture(asset_case(
        "photo.png",
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 2, 0, 0, 0, 0, 1,
            8, 0, 0, 0, 0, 141, 208, 73, 170, 0, 0, 0, 14, 73, 68, 65, 84, 120, 156, 99, 96, 24, 5,
            35, 26, 0, 0, 2, 1, 0, 1, 193, 164, 12, 8, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96,
            130,
        ],
    ))
}

#[component]
fn SvgCase() -> impl IntoElement {
    surface_fixture(asset_case(
        "photo.svg",
        b"<svg onload='alert(1)'/>".to_vec(),
    ))
}

#[component]
fn BinaryCase() -> impl IntoElement {
    let mut bytes = vec![0; 257];
    bytes[..4].copy_from_slice(b"\x00ABC");
    bytes[256] = 0xff;
    surface_fixture(asset_case("data.zip", bytes))
}

#[derive(Clone, PartialEq, Props)]
struct BinaryEndpoint {
    port: u16,
}

fn binary_cap_dir(port: u16) -> PathBuf {
    std::env::temp_dir().join(format!("t3-ui-binary-cap-{}-{port}", std::process::id()))
}

#[component]
fn LargeBinaryCase(endpoint: BinaryEndpoint) -> impl IntoElement {
    let io = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("binary fixture runtime");
    let handle = io.handle().clone();
    cleanup(move || drop(io));
    let dir = binary_cap_dir(endpoint.port);
    let url = format!("http://127.0.0.1:{}/asset", endpoint.port);
    let mut setup = asset_case("large.zip", Vec::new());
    setup.viewer.asset_loader = Some(Rc::new(move |limit| {
        let config = NativeConfig::new(&dir, Box::new(EphemeralSecretStore::default()));
        let handle = handle.clone();
        let url = url.clone();
        async move {
            let mut opening = pin!(NativePlatform::open(config));
            let platform = poll_fn(|cx| {
                let _entered = handle.enter();
                opening.as_mut().poll(cx)
            })
            .await
            .expect("native platform");
            platform
                .http(HttpRequest {
                    method: "GET".into(),
                    url,
                    headers: Default::default(),
                    body: Vec::new(),
                    credentials: Credentials::Omit,
                    max_response_bytes: limit,
                })
                .await
                .map(|response| response.body)
                .map_err(|error| match error {
                    PlatformError::TooLarge => AssetReadError::TooLarge,
                    _ => AssetReadError::Unavailable,
                })
        }
        .boxed_local()
    }));
    surface_fixture(setup)
}

#[component]
fn UnknownWorkspaceBinaryCase() -> impl IntoElement {
    surface_fixture(asset_case("/repo/data.dat", b"\x00ABC".to_vec()))
}

#[test]
fn a_raster_preview_fits_and_zooms() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<ImageCase>());
        app.wait_for("text:512 × 1").expect("intrinsic raster size");
        app.press("role:button[Hide file explorer]")
            .expect("full preview width");
        let fitted = if viewport == PHONE {
            "text:/^7[0-9]%$/"
        } else {
            "text:100%"
        };
        app.wait_for(fitted).expect("fitted scale");
        app.press("role:button[Actual image size]")
            .expect("actual size");
        app.wait_for("text:100%").expect("actual scale");
        app.press("role:button[Zoom in]").expect("zoom in");
        app.wait_for("text:125%").expect("zoomed scale");
        app.press("role:button[Fit image]").expect("fit");
        app.wait_for(fitted).expect("fitted scale again");
    }
}

#[test]
fn a_workspace_svg_never_mounts_as_an_image() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<SvgCase>());
        app.wait_for("text:Unable to load image.")
            .expect("unsafe image refused");
        assert_eq!(
            app.screen().count("role:image[photo.svg]").expect("images"),
            0
        );
    }
}

#[test]
fn a_binary_read_failure_opens_a_paged_hex_preview() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<BinaryCase>());
        app.wait_for(r"text:/00 41 42 43[^\n]*\.ABC/")
            .expect("hex bytes and ASCII");
        app.press("role:button[Next page]").expect("next page");
        app.wait_for("text:/00000100.*FF/")
            .expect("last byte on its own page");
        app.press("role:button[Previous page]")
            .expect("previous page");
        app.wait_for("text:/00 41 42 43/")
            .expect("first page again");
    }
}

#[test]
fn a_binary_file_above_the_preview_cap_is_refused() {
    for viewport in [DESKTOP, PHONE] {
        let server = TcpListener::bind(("127.0.0.1", 0)).expect("binary asset endpoint");
        let address = server.local_addr().expect("loopback address");
        let responder = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().expect("preview request");
            let mut reader = BufReader::new(&mut stream);
            loop {
                let mut line = String::new();
                let received = reader.read_line(&mut line).expect("request header");
                assert!(received > 0, "GET has a complete set of headers");
                if line == "\r\n" {
                    break;
                }
            }
            // The real adapter must refuse the length before consuming a body.
            // Without the platform cap, this incomplete response is a load error.
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 52428801\r\nConnection: close\r\n\r\n",
                )
                .expect("oversized length response");
        });
        let port = address.port();
        let dir = binary_cap_dir(port);
        std::fs::create_dir(&dir).expect("isolated binary cap data directory");
        let mut app = start_root(
            viewport,
            Root::new::<LargeBinaryCase>(move || BinaryEndpoint { port }),
        );
        let notice = app.wait_for("text:Preview limited to files under 50 MB.");
        drop(app);
        std::fs::remove_dir_all(dir).expect("remove fixture data");
        notice.expect("platform cap notice");
        responder.join().expect("fixture served the preview");
    }
}

#[test]
fn an_unknown_workspace_extension_keeps_the_scoped_read_error() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<UnknownWorkspaceBinaryCase>());
        app.wait_for("text:The file is binary and cannot be displayed as text.")
            .expect("no workspace-scoped asset grant for an unknown extension");
    }
}

#[component]
fn BinaryAttachmentCase() -> impl IntoElement {
    let viewer = FakeViewer::default();
    viewer
        .assets
        .borrow_mut()
        .insert("stored-attachment".into(), b"\x00ABC".to_vec());
    surface_fixture_with_attachment(
        Setup {
            files: FilesRuntime(Rc::new(FakeFiles::default())),
            viewer,
            open: None,
        },
        Some(
            serde_json::from_value(serde_json::json!({
                "type": "file",
                "id": "stored-attachment",
                "name": "sample",
                "mimeType": "Application/ZIP; charset=binary",
                "sizeBytes": 4
            }))
            .expect("attachment contract"),
        ),
    )
}

#[test]
fn an_attachment_tab_previews_the_attachment_by_id() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<BinaryAttachmentCase>());
        app.wait_for("text:Attachment").expect("attachment chrome");
        app.wait_for("text:/00 41 42 43/")
            .expect("signed attachment bytes");
    }
}

#[component]
fn TruncatedNotebookCase() -> impl IntoElement {
    let notebook =
        br##"{"nbformat":4,"cells":[{"cell_type":"markdown","source":"# Loaded in full"}]}"##;
    let path = "large-notebook.ipynb";
    let bytes = [b"\xef\xbb\xbf", notebook.as_slice()].concat();
    let setup = asset_case(path, bytes);
    let mut partial = contents(path, "{\"nbformat\":4,");
    Rc::make_mut(partial.data.as_mut().expect("file data")).truncated = true;
    setup.viewer.files.borrow_mut().insert(path.into(), partial);
    surface_fixture(setup)
}

#[test]
fn a_truncated_workspace_notebook_uses_the_bounded_asset_read() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<TruncatedNotebookCase>());
        app.wait_for("text:Loaded in full")
            .expect("full notebook from the signed asset");
    }
}

const NOTEBOOK_PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

fn display(data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"output_type": "display_data", "data": data})
}

fn notebook_fixture(cells: Vec<serde_json::Value>) -> Setup {
    setup(
        "saved.ipynb",
        &serde_json::json!({"nbformat": 4, "cells": cells}).to_string(),
    )
}

fn saved_cell(outputs: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({"cell_type": "code", "source": "", "outputs": outputs})
}

fn raster_header(width: u32, height: u32) -> String {
    // Headless never decodes the image. Change only the header dimensions to exercise
    // admission without allocating a bitmap or adding large compressed fixtures.
    let uri = format!("data:image/png;base64,{NOTEBOOK_PNG}");
    let (_, mut bytes) = nsh_core::image::decode_data_uri(&uri).expect("PNG fixture");
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    t3_client::workspace::project_files::assets::preview_data_url("image/png", &bytes)
        .strip_prefix("data:image/png;base64,")
        .expect("PNG URL")
        .to_owned()
}

#[component]
fn NotebookFillsBudget() -> impl IntoElement {
    let oversized = display(serde_json::json!({
        "image/png": raster_header(2_001, 2_000), "text/plain": "Oversize fallback"
    }));
    let mut outputs = vec![oversized];
    for index in 1..=5 {
        outputs.push(display(serde_json::json!({
            "image/png": raster_header(2_000, 2_000), "text/plain": format!("Budget fallback {index}")
        })));
    }
    surface_fixture(notebook_fixture(vec![saved_cell(outputs)]))
}

#[test]
fn notebook_rasters_are_capped_per_output_and_per_notebook() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<NotebookFillsBudget>());
        app.wait_for("text:Oversize fallback")
            .expect("per-output cap");
        app.wait_for("text:Budget fallback 5").expect("total cap");
        assert_eq!(
            app.screen()
                .count("role:image[Cell 1 output]")
                .expect("saved images"),
            4
        );
        assert!(!app.screen().shows("Budget fallback 4"));
    }
}

#[component]
fn NotebookTables() -> impl IntoElement {
    // One table of 15 columns by 100 rows (1,500 cells) in each of three markdown cells; the
    // first cell of its header names it.
    let table = |n: usize| {
        let header = format!("|grid-{n}{}|\n", "|h".repeat(14));
        let delimiter = format!("{}|\n", "|-".repeat(15));
        let row = format!("{}|\n", "|c".repeat(15));
        format!("{header}{delimiter}{}", row.repeat(99))
    };
    let cells = (1..=3)
        .map(|n| serde_json::json!({"cell_type": "markdown", "source": table(n)}))
        .collect();
    surface_fixture(notebook_fixture(cells))
}

#[test]
fn the_markdown_cells_of_a_notebook_draw_tables_from_one_budget() {
    // The notebook allows 4,000 table cells in all: the first two cells' tables are drawn as
    // grids, the third reads as lines of cells (its header's cells joined), not a grid of its own.
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<NotebookTables>());
        app.wait_for("text:grid-1")
            .expect("the first table is a grid");
        app.wait_for("text:grid-2")
            .expect("the second table is a grid");
        app.wait_for("text:/grid-3 \\| h/")
            .expect("the third table reads as lines");
        assert_eq!(app.screen().count("text:grid-1").expect("grids"), 1);
        assert_eq!(app.screen().count("text:grid-2").expect("grids"), 1);
        assert_eq!(app.screen().count("text:grid-3").expect("grids"), 0);
    }
}

#[component]
fn NotebookOutputFallbacks() -> impl IntoElement {
    surface_fixture(notebook_fixture(vec![
        saved_cell(vec![
            display(serde_json::json!({"image/png": "YWJj", "text/plain": "Bad-image fallback"})),
            serde_json::json!({
                "output_type": "display_data",
                "data": {"image/png": "?"}, "metadata": {"image/png": {"alt": "Image description"}}
            }),
            display(serde_json::json!({
                "image/png": NOTEBOOK_PNG, "text/plain": "Decoder-error fallback"
            })),
        ]),
        saved_cell(vec![
            display(serde_json::json!({
                "text/html": "<script>hidden-script</script>", "text/plain": "Plain HTML fallback"
            })),
            display(serde_json::json!({"text/html": "<img src='https://external.invalid'>"})),
            display(serde_json::json!({
                "application/vnd.jupyter.widget-view+json": {"model_id": "private-widget"},
                "application/javascript": "private-js"
            })),
        ]),
    ]))
}

#[test]
fn notebook_refusals_render_only_inert_fallbacks() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<NotebookOutputFallbacks>());
        app.wait_for("text:Bad-image fallback")
            .expect("signature refusal");
        app.wait_for("text:Image description")
            .expect("encoded image alt");
        app.wait_for("text:Plain HTML fallback")
            .expect("HTML text fallback");
        app.wait_for("text:HTML output not shown")
            .expect("HTML fallback notice");
        app.wait_for("role:image[Cell 1 output]")
            .expect("valid raster");
        app.fail_images("data:*").expect("platform decode failure");
        app.wait_for("text:Decoder-error fallback")
            .expect("decode refusal");
        assert_eq!(
            app.screen()
                .count("role:image[Cell 1 output]")
                .expect("removed image"),
            0
        );
        for untrusted in [
            "hidden-script",
            "private-widget",
            "private-js",
            "https://external.invalid",
        ] {
            assert!(!app.screen().shows(untrusted));
        }
    }
}

#[component]
fn NotebookPages() -> impl IntoElement {
    let large = raster_header(2_000, 2_000);
    let mut cells = vec![saved_cell(vec![
        display(
            serde_json::json!({"image/png": large})
        );
        4
    ])];
    for index in 2..=43 {
        let mut data = serde_json::json!({"text/plain": format!("Output {index}")});
        if index == 21 {
            data["image/png"] = NOTEBOOK_PNG.into();
        }
        cells.push(saved_cell(vec![display(data)]));
    }
    surface_fixture(notebook_fixture(cells))
}

#[test]
fn notebook_paging_keeps_the_first_raster_mounted() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<NotebookPages>());
        let first = "role:button[Show more cells (23 remaining)]";
        app.wait_for(first).expect("first page");
        let image_id = app
            .screen()
            .layout_nodes()
            .iter()
            .find(|node| node.kind == nsh_core::ViewKind::Image)
            .expect("first raster")
            .id;
        app.press(first).expect("show the next batch");
        app.wait_for("text:Output 21").expect("new output");
        assert!(
            app.screen()
                .layout_nodes()
                .iter()
                .any(|node| node.id == image_id),
            "the first raster must keep its native node"
        );
        assert_eq!(
            app.screen()
                .count("role:image[Cell 1 output]")
                .expect("first page rasters"),
            4,
            "append keeps earlier admissions and the same budget"
        );
        let last = "role:button[Show more cells (3 remaining)]";
        app.wait_for(last).expect("remaining count");
        app.press(last).expect("show the final batch");
        app.wait_for("text:Output 43").expect("final output");
        assert_eq!(
            app.screen()
                .count("role:button[/Show more cells/]")
                .expect("page control"),
            0
        );
    }
}

#[component]
fn RefusedAudioCase() -> impl IntoElement {
    provide_context(t3_ui::screens::panel::file_formats::FileMediaRuntime(
        Rc::new(NoPlayback),
    ));
    let mut setup = asset_case("sound.wav", Vec::new());
    setup.viewer.asset_loader = Some(Rc::new(|limit| {
        assert_eq!(limit, 12 * 1024 * 1024);
        async { Err(AssetReadError::Unavailable) }.boxed_local()
    }));
    surface_fixture(setup)
}

#[test]
fn a_refused_audio_asset_shows_a_load_failure() {
    let mut app = start_root(DESKTOP, Root::of::<RefusedAudioCase>());
    app.wait_for("text:Unable to load audio.")
        .expect("signed asset refusal");
}

#[component]
fn OversizedFontCase() -> impl IntoElement {
    let mut setup = asset_case("large.woff2", Vec::new());
    setup.viewer.asset_loader = Some(Rc::new(|limit| {
        assert_eq!(limit, 10 * 1024 * 1024);
        async { Err(AssetReadError::TooLarge) }.boxed_local()
    }));
    surface_fixture(setup)
}

#[test]
fn a_font_above_the_preview_cap_is_refused() {
    let mut app = start_root(PHONE, Root::of::<OversizedFontCase>());
    app.wait_for("text:Font previews are limited to 10 MB.")
        .expect("font cap");
}

#[component]
fn UnsupportedFontCase() -> impl IntoElement {
    surface_fixture(asset_case("damaged.ttf", b"Invalid font".to_vec()))
}

#[test]
fn an_unsupported_font_has_a_fallback() {
    let mut app = start_root(DESKTOP, Root::of::<UnsupportedFontCase>());
    app.wait_for("text:No preview for this file")
        .expect("font fallback");
    assert!(app.screen().shows("The font is damaged or unsupported."));
}

#[component]
fn ZipInspectionCase() -> impl IntoElement {
    surface_fixture(asset_case(
        "notes.zip",
        vec![
            80, 75, 3, 4, 20, 0, 0, 0, 0, 0, 88, 32, 125, 93, 143, 94, 94, 96, 17, 0, 0, 0, 17, 0,
            0, 0, 15, 0, 0, 0, 102, 111, 108, 100, 101, 114, 47, 110, 111, 116, 101, 46, 116, 120,
            116, 65, 110, 32, 97, 114, 99, 104, 105, 118, 101, 100, 32, 110, 111, 116, 101, 46, 80,
            75, 1, 2, 20, 3, 20, 0, 0, 0, 0, 0, 88, 32, 125, 93, 143, 94, 94, 96, 17, 0, 0, 0, 17,
            0, 0, 0, 15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 128, 1, 0, 0, 0, 0, 102, 111, 108, 100,
            101, 114, 47, 110, 111, 116, 101, 46, 116, 120, 116, 80, 75, 5, 6, 0, 0, 0, 0, 1, 0, 1,
            0, 61, 0, 0, 0, 62, 0, 0, 0, 0, 0,
        ],
    ))
}

#[test]
fn a_zip_preview_browses_folders_and_inspects_an_entry() {
    let mut app = start_root(DESKTOP, Root::of::<ZipInspectionCase>());
    app.wait_for("text:Archive contents")
        .expect("archive inspection");
    app.press("role:button[folder]").expect("open folder");
    app.press("role:button[note.txt]").expect("inspect entry");
    app.wait_for("text:An archived note.")
        .expect("entry contents");
    app.press("role:button[Back to archive]")
        .expect("close entry");
    app.wait_for("role:button[note.txt]")
        .expect("returned to folder");
}

struct NoPlayback;

impl t3_ui::screens::panel::file_formats::FileMediaPlatform for NoPlayback {
    fn playback(
        &self,
        kind: t3_ui::screens::panel::file_formats::PlaybackKind,
        name: String,
        bytes: std::sync::Arc<Vec<u8>>,
        _: Memo<bool>,
    ) -> AnyElement {
        assert_eq!(bytes.as_slice(), b"fixture");
        text(format!("{kind:?} fixture: {name}")).into_element()
    }

    fn font(
        &self,
        _: std::sync::Arc<t3_ui::screens::panel::file_formats::FontSpecimen>,
    ) -> AnyElement {
        view().into_element()
    }
}

#[component]
fn AudioPlaybackCase() -> impl IntoElement {
    provide_context(t3_ui::screens::panel::file_formats::FileMediaRuntime(
        Rc::new(NoPlayback),
    ));
    surface_fixture(asset_case("recording.wav", b"fixture".to_vec()))
}

#[component]
fn VideoAttachmentCase() -> impl IntoElement {
    provide_context(t3_ui::screens::panel::file_formats::FileMediaRuntime(
        Rc::new(NoPlayback),
    ));
    let mut setup = asset_case("unused", Vec::new());
    setup
        .viewer
        .assets
        .borrow_mut()
        .insert("sent-video".into(), b"fixture".to_vec());
    setup.open = None;
    let attachment = serde_json::from_value(serde_json::json!({
        "type": "file", "id": "sent-video", "name": "Clip", "mimeType": "VIDEO/MP4",
        "sizeBytes": 7,
    }))
    .expect("attachment");
    surface_fixture_with_attachment(setup, Some(attachment))
}

#[test]
fn files_and_attachments_mount_bounded_playback_through_the_platform() {
    let mut audio = start_root(DESKTOP, Root::of::<AudioPlaybackCase>());
    audio
        .wait_for("text:Audio fixture: recording.wav")
        .expect("authorized workspace audio");
    let mut video = start_root(PHONE, Root::of::<VideoAttachmentCase>());
    video
        .wait_for("text:Video fixture: Clip")
        .expect("authorized video attachment");
}

#[component]
fn OversizedVideoCase() -> impl IntoElement {
    provide_context(t3_ui::screens::panel::file_formats::FileMediaRuntime(
        Rc::new(NoPlayback),
    ));
    let mut setup = asset_case("movie.mp4", Vec::new());
    setup.viewer.asset_loader = Some(Rc::new(|limit| {
        assert_eq!(limit, 50 * 1024 * 1024);
        async { Err(AssetReadError::TooLarge) }.boxed_local()
    }));
    surface_fixture(setup)
}

#[test]
fn excessive_video_bytes_never_reach_the_playback_platform() {
    let mut app = start_root(PHONE, Root::of::<OversizedVideoCase>());
    app.wait_for("text:Video previews are limited to 50 MB.")
        .expect("video cap");
}

#[component]
fn FontSpecimenCase() -> impl IntoElement {
    surface_fixture(asset_case(
        "Inter.woff2",
        include_bytes!("../../assets/fonts/inter-latin-wght-normal.woff2").to_vec(),
    ))
}

#[test]
fn a_workspace_font_shows_a_glyph_specimen() {
    let mut app = start_root(PHONE, Root::of::<FontSpecimenCase>());
    app.wait_for("text:Font preview").expect("specimen");
    assert!(app.screen().shows("64 px"));
}

fn hostile(path: &str, bytes: &[u8]) -> impl IntoElement {
    surface_fixture(asset_case(path, bytes.to_vec()))
}

// The generators for these files are in notes/reports/linux-media-fixtures.
#[component]
fn CyclicDatabaseCase() -> impl IntoElement {
    hostile(
        "cyclic.sqlite",
        include_bytes!("../fixtures/preview/cyclic-btree.sqlite"),
    )
}

#[test]
fn a_cyclic_database_previews_with_a_capped_row_count() {
    // 24 KB whose `count(*)` walks 585^4 leaves in one opcode.
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_root(viewport, Root::of::<CyclicDatabaseCase>());
        app.wait_for("text:1–50 of 1,000,000+")
            .expect("a capped count instead of a walk that never ends");
    }
}

#[component]
fn WalDatabaseCase() -> impl IntoElement {
    hostile(
        "notes.sqlite",
        include_bytes!("../fixtures/preview/wal-mode.sqlite"),
    )
}

#[test]
fn a_database_last_written_in_wal_mode_is_not_reported_damaged() {
    let mut app = start_root(DESKTOP, Root::of::<WalDatabaseCase>());
    app.wait_for("text:1–3 of 3").expect("rows of the WAL file");
    app.wait_for("text:second").expect("a row");
    assert!(!app.screen().shows("damaged"));
}

#[component]
fn CompositeFontBombCase() -> impl IntoElement {
    hostile(
        "composite.ttf",
        include_bytes!("../fixtures/preview/composite-bomb.ttf"),
    )
}

#[component]
fn SubroutineFontBombCase() -> impl IntoElement {
    hostile(
        "subroutines.otf",
        include_bytes!("../fixtures/preview/subroutine-bomb.otf"),
    )
}

#[test]
fn a_font_that_expands_without_bound_settles_to_the_fallback() {
    // 3 KB of composite glyphs (100^4 outlines) and 2 KB of CFF subroutines (100^8 calls).
    let mut composite = start_root(DESKTOP, Root::of::<CompositeFontBombCase>());
    composite
        .wait_for("text:No preview for this file")
        .expect("composite glyph bomb refused");
    assert!(
        composite
            .screen()
            .shows("The font is damaged or unsupported.")
    );
    let mut subroutines = start_root(PHONE, Root::of::<SubroutineFontBombCase>());
    subroutines
        .wait_for("text:No preview for this file")
        .expect("subroutine bomb refused");
}

#[component]
fn TraversalArchiveCase() -> impl IntoElement {
    hostile(
        "traversal.tar",
        include_bytes!("../fixtures/preview/traversal.tar"),
    )
}

#[test]
fn an_archive_shows_traversal_names_as_stored_and_keeps_colliding_entries() {
    let mut app = start_root(DESKTOP, Root::of::<TraversalArchiveCase>());
    app.wait_for("text:/Some entry names contain/")
        .expect("traversal notice");
    app.wait_for("role:button[⚠ ..]")
        .expect("the .. folder, marked");
    app.wait_for("role:button[⚠ /]")
        .expect("the absolute path's folder, marked");
    assert_eq!(
        app.screen().count("role:button[dup]").expect("rows"),
        2,
        "both entries named dup"
    );
    app.press("role:button[⚠ ..]").expect("open ..");
    app.wait_for("role:button[⚠ ..]")
        .expect("../ holds ../etc and ..: the next .. level");
}

/// The helper process the previews start in these tests: this test binary, run as the one test
/// below. A shell's `main` does the same through `run_preview_helper_if_requested`.
const HELPER_ENTRY: &str = "T3_UI_FILES_TEST_HELPER";

#[test]
fn serve_as_the_preview_helper() {
    if std::env::var_os(HELPER_ENTRY).is_some() {
        std::process::exit(t3_ui::screens::panel::file_formats::serve_preview_helper());
    }
}

fn helper() -> t3_ui::screens::panel::file_formats::PreviewHelper {
    t3_ui::screens::panel::file_formats::PreviewHelper(
        t3_platform::isolated::Launcher::current_exe([
            "--exact",
            "files_3::serve_as_the_preview_helper",
            "--nocapture",
            "--test-threads=1",
        ])
        .expect("this test binary")
        .env(HELPER_ENTRY, "1"),
    )
}

#[component]
fn HelperFontCase() -> impl IntoElement {
    provide_context(helper());
    surface_fixture(asset_case(
        "Inter.woff2",
        include_bytes!("../../assets/fonts/inter-latin-wght-normal.woff2").to_vec(),
    ))
}

#[component]
fn HelperSubroutineFontBombCase() -> impl IntoElement {
    provide_context(helper());
    hostile(
        "subroutines.otf",
        include_bytes!("../fixtures/preview/subroutine-bomb.otf"),
    )
}

#[component]
fn NestedViewsCase() -> impl IntoElement {
    hostile(
        "nested.sqlite",
        include_bytes!("../fixtures/preview/nested-views.sqlite"),
    )
}

#[component]
fn HelperNestedViewsCase() -> impl IntoElement {
    provide_context(helper());
    hostile(
        "nested.sqlite",
        include_bytes!("../fixtures/preview/nested-views.sqlite"),
    )
}

#[test]
fn a_font_previews_through_the_helper_process() {
    let mut app = start_root(PHONE, Root::of::<HelperFontCase>());
    app.wait_for("text:Font preview").expect("specimen");
    assert!(app.screen().shows("64 px"));
}

#[test]
fn a_font_bomb_that_needs_the_helper_is_refused_by_it() {
    // Without a helper a CFF font only says it needs the desktop app; with one it was decoded
    // there, and the work estimate refused it.
    let mut app = start_root(DESKTOP, Root::of::<HelperSubroutineFontBombCase>());
    app.wait_for("text:The font is damaged or unsupported.")
        .expect("refused by the helper");
    let mut inline = start_root(DESKTOP, Root::of::<SubroutineFontBombCase>());
    inline
        .wait_for("text:This font can't be previewed here.")
        .expect("no helper to decode a CFF font");
}

#[test]
fn a_database_of_nested_views_previews_at_once() {
    // 28 KB of views that made SQLite compile gigabytes just to list the tables, in a helper
    // process and without one.
    for (viewport, root) in [
        (DESKTOP, Root::of::<HelperNestedViewsCase>()),
        (PHONE, Root::of::<NestedViewsCase>()),
    ] {
        let mut app = start_root(viewport, root);
        app.wait_for("text:1–1 of 1").expect("the table's row");
        assert!(!app.screen().shows("damaged"));
    }
}

/// FilePreviewPanel wraps a workspace image in MediaActions: its paths copy, relative to the
/// workspace, and Save image reads the file's asset (`prv_media` covers the save itself).
#[test]
fn a_workspace_image_has_the_media_menu() {
    // A context menu opens with a mouse: a desktop, not the default phone idiom.
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        ..EngineConfig::new(Root::of::<ImageCase>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("file surface starts");
    app.wait_for("text:512 × 1").expect("image");
    app.right_click(r"label:/^\/repo\/photo\.png$/")
        .expect("open the media menu");
    app.press("role:menuitem[Copy relative path]")
        .expect("copy the relative path");
    assert_eq!(app.screen().clipboard(), Some("photo.png"));
    app.right_click(r"label:/^\/repo\/photo\.png$/")
        .expect("reopen the media menu");
    app.press("role:menuitem[Save image]")
        .expect("the file viewer's image can be saved");
}

/// `count` lines of 64 bytes: `line 0000042 xxxx…\n`.
fn numbered(count: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(count * 64);
    for line in 0..count {
        let start = bytes.len();
        bytes.extend_from_slice(format!("line {line:07} ").as_bytes());
        bytes.resize(start + 63, b'x');
        bytes.push(b'\n');
    }
    bytes
}

/// What a large-file case is built from, handed to the engine thread that builds it.
#[derive(Default)]
struct LargeInput {
    path: &'static str,
    bytes: Vec<u8>,
    line: Option<f64>,
    asked: crate::files_2::RangesAsked,
    hold: Option<futures::future::Shared<futures::channel::oneshot::Receiver<()>>>,
    refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The line a "Reveal again" button asks the open file for.
    again: Option<f64>,
}

static LARGE: std::sync::Mutex<Option<LargeInput>> = std::sync::Mutex::new(None);
static LARGE_START: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A text file past the 1 MB read: the read holds its first megabyte, flagged truncated. A
/// smaller file is read whole.
fn large_setup(input: LargeInput) -> (Setup, Option<f64>, Option<f64>) {
    let LargeInput {
        path,
        bytes,
        line,
        asked,
        hold,
        refuse,
        again,
    } = input;
    let viewer = FakeViewer {
        ranges_asked: asked,
        hold_ranges: hold,
        refuse_ranges: refuse,
        ..FakeViewer::default()
    };
    let head = bytes.len().min(1024 * 1024);
    let head = String::from_utf8(bytes[..head].to_vec()).expect("text fixture");
    let mut view = contents(path, &head);
    if let Some(data) = view.data.as_mut() {
        let data = Rc::make_mut(data);
        data.truncated = bytes.len() > head.len();
        data.byte_length = bytes.len() as u64;
    }
    viewer.files.borrow_mut().insert(path.into(), view);
    viewer
        .ranged
        .borrow_mut()
        .insert(format!("/repo/{path}"), Rc::new(bytes));
    let setup = Setup {
        files: FilesRuntime(Rc::new(FakeFiles::default())),
        viewer,
        open: Some(path.into()),
    };
    (setup, line, again)
}

#[component]
fn LargeCase() -> impl IntoElement {
    let input = LARGE.lock().expect("case slot").take().expect("case");
    let (setup, line, again) = large_setup(input);
    view()
        .flex_1()
        .child(crate::files_2::surface_fixture_revealing(
            setup, None, line, again,
        ))
        .child(t3_ui::ui::toast::toast_provider(
            view(),
            t3_ui::ui::toast::Position::TopRight,
        ))
}

fn start_large(viewport: (f32, f32), input: LargeInput) -> Headless {
    let _one_at_a_time = LARGE_START.lock().unwrap_or_else(|e| e.into_inner());
    *LARGE.lock().expect("case slot") = Some(input);
    let app = start_root(viewport, Root::of::<LargeCase>());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while LARGE.lock().expect("case slot").is_some() {
        assert!(
            std::time::Instant::now() < deadline,
            "the case was never built"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    app
}

#[test]
fn a_text_file_past_one_megabyte_is_read_whole_in_ranges_and_reveals_its_last_lines() {
    let bytes = numbered(40_000); // 2.56 MB
    let size = t3_client::services::assets::format_attachment_size(bytes.len() as u64);
    for viewport in [DESKTOP, PHONE] {
        let asked = crate::files_2::RangesAsked::default();
        let mut app = start_large(
            viewport,
            LargeInput {
                path: "logs/big.log",
                bytes: bytes.clone(),
                line: Some(39_990.0),
                asked: asked.clone(),
                ..LargeInput::default()
            },
        );
        app.wait_for("text:Full file").expect("the whole-file view");
        app.wait_for(&format!("text:40,000 lines · {size}"))
            .expect("every line indexed");
        app.wait_for("text:/^line 0039989 x+$/")
            .expect("the requested line, past the first megabyte");
        assert!(!app.screen().shows("Loading the rest of the file…"));
        assert!(
            !app.screen()
                .shows("Preview limited to the first 1 MB of a 2,560,000 byte file.")
        );
        let asked = asked.lock().unwrap();
        assert_eq!(
            (asked[0].1, asked[0].2),
            (0, 16_383),
            "the first screen first"
        );
        assert!(asked.iter().all(|(resource, ..)| matches!(
            resource,
            t3_contracts::assets::AssetResource::MediaFile {
                path,
                disposition: Some(t3_contracts::assets::DownloadDisposition::Attachment),
                ..
            } if path.0 == "/repo/logs/big.log"
        )));
    }
}

/// FilePreviewPanel passes a new `revealLine` to the open viewer, which scrolls; LargeTextViewer
/// reads the file again only for a new URL or delimiter.
#[test]
fn a_line_revealed_in_an_open_file_scrolls_without_reading_it_again() {
    let bytes = numbered(40_000);
    let asked = crate::files_2::RangesAsked::default();
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "logs/big.log",
            bytes,
            line: Some(1.0),
            asked: asked.clone(),
            again: Some(39_990.0),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:/^40,000 lines · [^I]/")
        .expect("every line indexed");
    app.wait_for("text:/^line 0000000 x+$/")
        .expect("the first line");
    let read = asked.lock().unwrap().len();
    app.press("role:button[Reveal again]").expect("reveal");
    app.wait_for("text:/^line 0039989 x+$/")
        .expect("the open file scrolls to the line");
    assert!(app.screen().shows("Full file"));
    assert_eq!(
        asked.lock().unwrap().len(),
        read,
        "a reveal in the open file read it again"
    );
    // A file inside the 1 MB read scrolls the same way.
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "small.log",
            bytes: numbered(5_000),
            line: Some(1.0),
            again: Some(4_990.0),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:/line 0000000 x+/")
        .expect("the first line");
    assert!(!app.screen().shows("line 0004989"));
    app.press("role:button[Reveal again]").expect("reveal");
    app.wait_for("text:/line 0004989 x+/")
        .expect("the open file scrolls to the line");
}

/// LargeTextViewer hands VirtualTablePreview its `revealLine` only once `meta.complete`; a jump
/// made while later ranges are outstanding would land on the last row indexed so far.
#[test]
fn a_requested_line_waits_for_the_whole_file_to_be_indexed() {
    let (release, hold) = futures::channel::oneshot::channel::<()>();
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "big.log",
            bytes: numbered(40_000),
            line: Some(39_990.0),
            hold: Some(hold.shared()),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:256 lines · Indexing…")
        .expect("the first screen is counted");
    app.wait_for("text:/^line 0000000 x+$/")
        .expect("first screen drawn");
    drop(release);
    app.wait_for("text:/^40,000 lines · [^I]/")
        .expect("complete");
    app.wait_for("text:/^line 0039989 x+$/")
        .expect("the requested line once every line is indexed");
}

#[test]
fn the_rest_of_the_file_loads_under_a_notice_and_copy_waits_for_it() {
    let bytes = numbered(40_000);
    let (release, hold) = futures::channel::oneshot::channel::<()>();
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "big.log",
            bytes: bytes.clone(),
            hold: Some(hold.shared()),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:Loading the rest of the file…")
        .expect("the notice while ranges arrive");
    app.wait_for("text:256 lines · Indexing…")
        .expect("the first screen is counted");
    app.wait_for("text:/^line 0000000 x+$/")
        .expect("first screen drawn");
    app.press("role:button[Copy contents]").expect("copy");
    app.wait_for("text:Wait for the file to finish loading before copying.")
        .expect("copy waits for the whole file");
    drop(release);
    app.wait_for("text:/^40,000 lines · /").expect("complete");
    assert!(!app.screen().shows("Loading the rest of the file…"));
    app.press("role:button[Copy contents]").expect("copy");
    app.wait_for("role:button[Copied]").expect("copied");
    assert_eq!(
        app.screen()
            .clipboard()
            .map(|text| text.as_bytes().to_vec()),
        Some(bytes),
        "the whole file, not its first megabyte"
    );
}

#[test]
fn a_large_table_hands_off_to_ranged_reads_and_a_failure_can_be_retried() {
    let mut csv = b"name,qty\n".to_vec();
    for row in 0..60_000 {
        csv.extend_from_slice(format!("\"item, {row:06}\",{row}\n").as_bytes());
    }
    let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "data.csv",
            bytes: csv,
            refuse: refuse.clone(),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:The file could not be loaded. Close it and try again.")
        .expect("a failed read says so");
    refuse.store(false, std::sync::atomic::Ordering::SeqCst);
    app.press("role:button[Try again]").expect("retry");
    app.wait_for("text:/^60,000 rows · 2 columns · /")
        .expect("the table counts records past the first megabyte");
    assert!(app.screen().shows("name"), "the first record is the header");
    app.wait_for("text:item, 000000")
        .expect("a quoted cell keeps its comma");
    app.press("role:button[Show source]").expect("source");
    app.wait_for("text:/^60,001 lines · /")
        .expect("the same file as lines");
}

/// VirtualTablePreview names a column the first record leaves out by its letter
/// (`header?.[column] ?? columnLabel(column)`), and past 1,024 columns says the source keeps
/// them; this client has no Save file, so the notice names Source alone.
#[test]
fn a_wide_table_names_unnamed_columns_by_letter_and_points_to_the_source() {
    let mut csv = b"name\n".to_vec();
    let row = vec!["7"; 1_025].join(",");
    while csv.len() <= 1024 * 1024 {
        csv.extend_from_slice(row.as_bytes());
        csv.push(b'\n');
    }
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "wide.csv",
            bytes: csv,
            ..LargeInput::default()
        },
    );
    app.wait_for("text:/ rows · 1,024 columns · [^I]/")
        .expect("the table, capped at 1,024 columns");
    app.wait_for("text:Showing the first 1,024 columns. Source retains every column.")
        .expect("the notice");
    assert!(
        !app.screen().shows("Save"),
        "no Save file here to retain them"
    );
    app.wait_for("text:name").expect("the named column");
    app.wait_for("text:B")
        .expect("the next column by its letter");
}

/// The numbers a recycled list shows, read from texts starting with `prefix` and `width` digits
/// long, and from its digit-only row numbers (with group separators).
fn shown(app: &Headless, prefix: &str, width: usize) -> (Vec<usize>, Vec<usize>) {
    let texts = app.screen().texts();
    let mut rows: Vec<usize> = texts
        .iter()
        .filter_map(|t| t.strip_prefix(prefix)?.get(..width)?.parse().ok())
        .collect();
    let mut numbers: Vec<usize> = texts
        .iter()
        .filter(|t| !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == ','))
        .filter_map(|t| t.replace(',', "").parse().ok())
        .collect();
    rows.sort_unstable();
    numbers.sort_unstable();
    (rows, numbers)
}

/// Settles until the rows shown are one run with no gaps, at least `least` long, and each is
/// labelled with its number (`row + offset`); returns that run.
fn settled_run(
    app: &mut Headless,
    prefix: &str,
    width: usize,
    offset: usize,
    least: usize,
) -> std::ops::RangeInclusive<usize> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        app.settle();
        let (rows, numbers) = shown(app, prefix, width);
        let run = rows.first().copied().unwrap_or(0)..=rows.last().copied().unwrap_or(0);
        let whole = rows.len() >= least
            && rows.windows(2).all(|w| w[1] == w[0] + 1)
            && rows.iter().map(|r| r + offset).collect::<Vec<_>>() == numbers;
        if whole {
            return run;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "rows never settled into one labelled run: rows {rows:?}, numbers {numbers:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// fileLineReveal centres a revealed line in the viewport. Line 80 ends its 40-line chunk, so a
/// chunk opened at the top of the view would leave it out of sight.
#[test]
fn a_line_revealed_in_a_small_file_is_centred() {
    for viewport in [DESKTOP, PHONE] {
        let mut app = start_large(
            viewport,
            LargeInput {
                path: "small.log",
                bytes: numbered(5_000),
                line: Some(80.0),
                ..LargeInput::default()
            },
        );
        app.wait_for("text:/line 0000079 x+/")
            .expect("the revealed line");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.settle();
            let nodes = app.screen().layout_nodes();
            let list = nodes
                .iter()
                .find(|node| node.test_id.as_deref() == Some("source-rows"))
                .map(|node| node.bounds);
            let line = nodes
                .iter()
                .find(|node| {
                    node.text
                        .as_ref()
                        .is_some_and(|text| text.text.text.starts_with("line 0000079 "))
                })
                .map(|node| node.bounds);
            if let (Some(list), Some(line)) = (list, line) {
                let middle = |b: Bounds<Points>| b.origin.y.0 + b.size.height.0 / 2.0;
                let off = (middle(line) - middle(list)).abs();
                if off <= line.size.height.0 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "line 80 is {off} points from the middle of the view at {viewport:?}"
                );
            } else {
                assert!(
                    std::time::Instant::now() < deadline,
                    "no source list or line 80 at {viewport:?}"
                );
            }
        }
    }
}

/// VirtualTablePreview's rows follow the scroll: a list cell shown for another row reads that
/// row's page and number. The pages come from the ranges already read, so scrolling reads none.
#[test]
fn scrolling_a_large_file_shows_the_rows_scrolled_to_and_reads_no_range() {
    let asked = crate::files_2::RangesAsked::default();
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "logs/big.log",
            bytes: numbered(40_000),
            line: Some(1.0),
            asked: asked.clone(),
            again: Some(39_990.0),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:/^40,000 lines · [^I]/")
        .expect("every line indexed");
    let first = settled_run(&mut app, "line ", 7, 1, 10);
    assert_eq!(*first.start(), 0, "the file opens at its first line");
    // The ranges read cover the file once, each starting where the last ended; the last may
    // ask past the end.
    let read = {
        let asked = asked.lock().unwrap();
        let mut next = 0;
        for (_, start, end) in asked.iter() {
            assert!(
                *start == next && next < 40_000 * 64,
                "ranges asked: {asked:?}"
            );
            next = end + 1;
        }
        assert!(next >= 40_000 * 64, "ranges asked: {asked:?}");
        asked.len()
    };
    app.scroll("id:large-text-rows", px(2_000.0))
        .expect("scroll down");
    let down = settled_run(&mut app, "line ", 7, 1, 10);
    assert!(*down.start() > 40, "two thousand points down: {down:?}");
    app.scroll("id:large-text-rows", px(6_000.0))
        .expect("scroll further");
    let further = settled_run(&mut app, "line ", 7, 1, 10);
    assert!(
        *further.start() > *down.end() + 32,
        "past the next page: {further:?} after {down:?}"
    );
    app.scroll("id:large-text-rows", px(-8_000.0))
        .expect("scroll back");
    let back = settled_run(&mut app, "line ", 7, 1, 10);
    assert_eq!(*back.start(), 0, "back at the first line: {back:?}");
    // Up from a line revealed near the end.
    app.press("role:button[Reveal again]").expect("reveal");
    app.wait_for("text:/^line 0039989 x+$/")
        .expect("the revealed line");
    app.scroll("id:large-text-rows", px(-2_000.0))
        .expect("scroll up");
    let up = settled_run(&mut app, "line ", 7, 1, 10);
    assert!(
        *up.start() > 39_800 && *up.end() < 39_989,
        "the lines before the revealed one: {up:?}"
    );
    assert_eq!(
        asked.lock().unwrap().len(),
        read,
        "scrolling read a range again"
    );
}

/// DelimitedTablePreview's rows follow the scroll as the large table's do.
#[test]
fn scrolling_a_table_shows_the_records_scrolled_to() {
    let mut csv = b"name,qty\n".to_vec();
    for row in 0..3_000 {
        csv.extend_from_slice(format!("item-{row:06},q{row}\n").as_bytes());
    }
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "items.csv",
            bytes: csv,
            ..LargeInput::default()
        },
    );
    app.wait_for("text:item-000000").expect("the table");
    let first = settled_run(&mut app, "item-", 6, 1, 10);
    assert_eq!(*first.start(), 0);
    app.scroll("id:table-rows", px(3_000.0))
        .expect("scroll down");
    let down = settled_run(&mut app, "item-", 6, 1, 10);
    assert!(*down.start() > 40, "three thousand points down: {down:?}");
    app.scroll("id:table-rows", px(-3_000.0))
        .expect("scroll back");
    let back = settled_run(&mut app, "item-", 6, 1, 10);
    assert_eq!(*back.start(), 0, "back at the first record: {back:?}");
}

/// CRC-32 (IEEE), as ZIP stores it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0_u32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xEDB8_8320 & 0_u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

/// A stored ZIP of `count` text files named `e-0000.txt` and on, each saying which it is.
fn zip_of_named_files(count: usize) -> Vec<u8> {
    let mut local = Vec::new();
    let mut central = Vec::new();
    for at in 0..count {
        let name = format!("e-{at:04}.txt");
        let data = format!("contents of entry {at:04}");
        // CRC-32, then the stored and the original size.
        let mut sums = crc32(data.as_bytes()).to_le_bytes().to_vec();
        sums.extend_from_slice(&(data.len() as u32).to_le_bytes());
        sums.extend_from_slice(&(data.len() as u32).to_le_bytes());
        let offset = local.len() as u32;
        local.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        local.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        local.extend_from_slice(&sums);
        local.extend_from_slice(&(name.len() as u16).to_le_bytes());
        local.extend_from_slice(&[0, 0]);
        local.extend_from_slice(name.as_bytes());
        local.extend_from_slice(data.as_bytes());
        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&sums);
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]); // extra, comment, disk, attributes
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let mut bytes = local;
    let central_at = bytes.len() as u32;
    bytes.extend_from_slice(&central);
    bytes.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(&(count as u16).to_le_bytes());
    bytes.extend_from_slice(&(count as u16).to_le_bytes());
    bytes.extend_from_slice(&(central.len() as u32).to_le_bytes());
    bytes.extend_from_slice(&central_at.to_le_bytes());
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

#[component]
fn WideArchiveCase() -> impl IntoElement {
    surface_fixture(asset_case("many.zip", zip_of_named_files(400)))
}

/// The archive's entry rows follow the scroll, and a row scrolled to opens its own entry.
#[test]
fn scrolling_an_archive_shows_the_entries_scrolled_to() {
    let mut app = start_root(DESKTOP, Root::of::<WideArchiveCase>());
    app.wait_for("role:button[e-0000.txt]")
        .expect("the archive");
    app.scroll("id:archive-entries", px(4_000.0))
        .expect("scroll down");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let entries = loop {
        app.settle();
        let (entries, _) = shown(&app, "e-", 4);
        if entries.len() >= 10 && entries.windows(2).all(|w| w[1] == w[0] + 1) {
            break entries;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "entries never settled into one run: {entries:?}"
        );
    };
    assert!(entries[0] > 40, "four thousand points down: {entries:?}");
    let at = entries[entries.len() / 2];
    app.press(&format!("role:button[e-{at:04}.txt]"))
        .expect("a row scrolled to");
    app.wait_for(&format!("text:/contents of entry {at:04}/"))
        .expect("its own entry");
    app.wait_for("role:button[Back to archive]")
        .expect("inside the entry");
}

static CRUMB_FOLDERS: std::sync::LazyLock<crate::files_1::FolderListings> =
    std::sync::LazyLock::new(Default::default);

#[component]
fn CrumbMenuCase() -> impl IntoElement {
    let viewer = FakeViewer::default();
    viewer.files.borrow_mut().insert(
        "src/lib/main.rs".into(),
        contents("src/lib/main.rs", "fn main() {}\n"),
    );
    viewer.files.borrow_mut().insert(
        "src/lib/util.rs".into(),
        contents("src/lib/util.rs", "pub fn util() {}\n"),
    );
    let files = FakeFiles {
        folders: CRUMB_FOLDERS.clone(),
        ..FakeFiles::default()
    };
    surface_fixture(Setup {
        files: FilesRuntime(Rc::new(files)),
        viewer,
        open: Some("src/lib/main.rs".into()),
    })
}

fn listing(
    paths: &[(&str, bool)],
    truncated: bool,
) -> t3_contracts::project::ProjectListEntriesResult {
    serde_json::from_value(serde_json::json!({
        "entries": paths
            .iter()
            .map(|(path, directory)| serde_json::json!({
                "path": path,
                "kind": if *directory { "directory" } else { "file" }
            }))
            .collect::<Vec<_>>(),
        "truncated": truncated,
    }))
    .expect("a folder listing")
}

#[test]
fn breadcrumb_menus_retry_a_failed_folder_and_say_when_entries_are_hidden() {
    CRUMB_FOLDERS
        .lock()
        .unwrap()
        .insert("src/lib".into(), Err("Unable to load folder.".into()));
    let mut app = start_root(DESKTOP, Root::of::<CrumbMenuCase>());
    app.wait_for("role:button[Browse lib]")
        .expect("a contents menu after the folder crumb");
    assert!(
        !app.screen().matches("role:button[Browse main.rs]").unwrap(),
        "the file crumb has none"
    );
    app.press("role:button[Browse lib]").expect("open the menu");
    app.wait_for("text:Retry loading folder")
        .expect("a failed first read");
    CRUMB_FOLDERS.lock().unwrap().insert(
        "src/lib".into(),
        Ok(listing(
            &[
                ("src/lib/util.rs", false),
                ("src/lib/main.rs", false),
                ("src/lib/inner", true),
            ],
            true,
        )),
    );
    CRUMB_FOLDERS
        .lock()
        .unwrap()
        .insert("src/lib/inner".into(), Ok(listing(&[], false)));
    app.press("role:menuitem[Retry loading folder]")
        .expect("retry");
    app.wait_for("text:Some workspace entries are not shown.")
        .expect("a truncated index says so");
    assert!(app.screen().shows("util.rs") && app.screen().shows("inner"));
    app.press("role:menuitem[inner]")
        .expect("browse a subfolder in place");
    app.wait_for("text:This folder is empty.")
        .expect("the subfolder");
    app.wait_for("text:Back to lib").expect("and the way back");
    app.press("role:menuitem[Back to lib]").expect("back");
    app.wait_for("role:menuitem[util.rs]")
        .expect("the folder again");
    app.press("role:menuitem[util.rs]").expect("open a file");
    app.wait_for("text:pub fn util() {}")
        .expect("the file opens");
}

/// Lane 32 review R3 item 1: a record past the first range with more columns widens the table,
/// and the rows already drawn take the new columns too, not only the header.
#[test]
fn rows_already_drawn_widen_when_a_later_record_adds_columns() {
    let mut csv = b"c0,c1\n".to_vec();
    for row in 0..30_000 {
        csv.extend_from_slice(format!("r{row:06},v{row:06}{}\n", "x".repeat(32)).as_bytes());
    }
    csv.extend_from_slice(b"late,row,three,four,five\n");
    let (release, hold) = futures::channel::oneshot::channel::<()>();
    let mut app = start_large(
        DESKTOP,
        LargeInput {
            path: "late.csv",
            bytes: csv,
            hold: Some(hold.shared()),
            ..LargeInput::default()
        },
    );
    app.wait_for("text:r000000")
        .expect("the first rows, at two columns");
    let cells = |app: &nsh_testing::Headless| {
        let nodes = app.screen().layout_nodes();
        let first = nodes
            .iter()
            .find(|node| {
                node.text
                    .as_ref()
                    .is_some_and(|text| text.text.text == "r000000")
            })
            .expect("first cell");
        nodes
            .iter()
            .filter(|node| node.parent == first.parent)
            .count()
    };
    assert_eq!(cells(&app), 2);
    drop(release);
    app.wait_for("text:/^30,001 rows · 5 columns · /")
        .expect("the late record widens the table");
    app.wait_until("widened", std::time::Duration::from_secs(5), |screen| {
        let nodes = screen.layout_nodes();
        nodes
            .iter()
            .find(|node| {
                node.text
                    .as_ref()
                    .is_some_and(|text| text.text.text == "r000000")
            })
            .is_some_and(|first| {
                nodes
                    .iter()
                    .filter(|node| node.parent == first.parent)
                    .count()
                    == 5
            })
    })
    .expect("the drawn first row has five cells");
}
