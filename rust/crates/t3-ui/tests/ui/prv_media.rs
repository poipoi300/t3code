//! `MediaActions` on an image: the context menu copies its path with the host's separator,
//! opens the file viewer, and offers save and copy only when the host can do them.
use crate::support::DESKTOP;
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use std::rc::Rc;
use t3_client::preview::media_actions::{MediaKind, MediaReference, MediaSource};
use t3_ui::{
    screens::preview::media::{MediaHost, media_actions},
    ui::toast::{Position, toast_provider},
};

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    can_read: bool,
}

#[component]
fn MediaFixture(props: FixtureProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    let opened = signal(false);
    let source = MediaSource {
        kind: MediaKind::Image,
        name: "shot.png".into(),
        src: Some("data:image/png;base64,AA==".into()),
        reference: Some(MediaReference::file(
            "C:/repo/shots/shot.png",
            Some("c:\\repo"),
        )),
        can_open_file: true,
        asset: None,
    };
    let content = view()
        .child(media_actions(
            source,
            MediaHost {
                can_read: props.can_read,
            },
            Some(Rc::new(move || opened.set(true))),
            text("Screenshot"),
        ))
        .child(when(opened, || text("File viewer opened")));
    toast_provider(content, Position::BottomRight)
}

fn start(can_read: bool) -> Headless {
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<MediaFixture>(move || FixtureProps { can_read }))
    })
    .expect("headless media actions")
}

#[test]
fn the_media_menu_copies_the_windows_path_and_opens_the_file() {
    let mut app = start(true);
    app.wait_for("Screenshot").expect("rendered");
    app.right_click("text:Screenshot").expect("open media menu");
    app.wait_for("role:menuitem[Copy full path]").expect("menu");
    app.press("role:menuitem[Copy relative path]")
        .expect("copy relative path");
    app.wait_for("Path copied").expect("toast");
    assert_eq!(app.screen().clipboard(), Some("shots\\shot.png"));
    app.right_click("text:Screenshot")
        .expect("reopen media menu");
    app.press("role:menuitem[Open in file viewer]")
        .expect("open file");
    app.wait_for("File viewer opened").expect("file viewer");
}

#[test]
fn without_host_file_access_only_the_path_copies_stay_enabled() {
    let mut app = start(false);
    app.wait_for("Screenshot").expect("rendered");
    app.right_click("text:Screenshot").expect("open media menu");
    app.wait_for("role:menuitem[Copy full path]").expect("menu");
    for disabled in ["Open in file viewer", "Save image", "Copy image"] {
        let selector = format!("role:menuitem[{disabled}]");
        app.press(&selector).ok();
        assert!(!app.screen().shows("File viewer opened"), "{disabled} ran");
    }
    app.right_click("text:Screenshot").ok();
    app.press("role:menuitem[Copy full path]")
        .expect("copy full path");
    app.wait_for("Path copied").expect("toast");
    assert_eq!(app.screen().clipboard(), Some("C:\\repo\\shots\\shot.png"));
}

// Save and Copy image.

/// A tiny PNG (`image/png`, 1×1).
const PNG: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAAAAAA6fptVAAAACklEQVR4nGNgAAAAAgABSK+kcQAAAABJRU5ErkJggg==";

fn png_bytes() -> Vec<u8> {
    nsh_core::image::decode_data_uri(&format!("data:image/png;base64,{PNG}"))
        .expect("PNG")
        .1
}

/// The bytes the fake client answers for an asset, and every read it was asked for. Shared: the
/// engine runs the component on its own thread.
#[derive(Default)]
struct AssetBytes {
    bytes: std::sync::Mutex<Option<Result<Vec<u8>, String>>>,
    /// While set, every read waits forever (an action still running).
    hang: std::sync::atomic::AtomicBool,
    reads: std::sync::Mutex<Vec<(t3_client::preview::media_bytes::MediaRead, usize)>>,
}

static ASSET_BYTES: std::sync::LazyLock<AssetBytes> = std::sync::LazyLock::new(Default::default);
/// The tests that set [`ASSET_BYTES`] run one at a time.
static ASSET_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The fake client's files service, over [`ASSET_BYTES`].
struct AssetFiles;

impl t3_ui::screens::panel::files_tree::FilesService for AssetFiles {
    fn tree(
        &self,
        _: &t3_client::types::EnvironmentId,
        _: &str,
        _: bool,
    ) -> Rc<dyn t3_ui::screens::panel::files_tree::FileTreeHandle> {
        unreachable!("the media menu reads no tree")
    }
    fn read_access(
        &self,
        _: &t3_client::types::EnvironmentId,
    ) -> t3_client::services::filesystem::ReadAccess {
        t3_client::services::filesystem::ReadAccess {
            allowed: true,
            pending: false,
            error: None,
        }
    }
    fn access_changes(
        &self,
        _: &t3_client::types::EnvironmentId,
    ) -> futures::stream::LocalBoxStream<'static, ()> {
        Box::pin(futures::stream::pending())
    }
    fn preference(
        &self,
        _: &'static str,
    ) -> futures::future::LocalBoxFuture<'static, Option<serde_json::Value>> {
        Box::pin(futures::future::ready(None))
    }
    fn set_preference(&self, _: &'static str, _: serde_json::Value) {}
    fn media_bytes(
        &self,
        read: t3_client::preview::media_bytes::MediaRead,
        limit: usize,
    ) -> futures::future::LocalBoxFuture<'static, Result<Vec<u8>, String>> {
        ASSET_BYTES.reads.lock().expect("reads").push((read, limit));
        if ASSET_BYTES.hang.load(std::sync::atomic::Ordering::SeqCst) {
            return Box::pin(futures::future::pending());
        }
        let answer = ASSET_BYTES
            .bytes
            .lock()
            .expect("bytes")
            .clone()
            .unwrap_or_else(|| Err("no bytes".into()));
        Box::pin(futures::future::ready(answer))
    }
}

#[derive(Clone, PartialEq, Props)]
struct ActionProps {
    src: Option<String>,
    reference: Option<String>,
    asset: bool,
}

#[component]
fn ActionFixture(props: ActionProps) -> impl IntoElement {
    t3_ui::theme::install(&Default::default());
    provide_context(t3_ui::screens::panel::files_tree::FilesRuntime(Rc::new(
        AssetFiles,
    )));
    let source = MediaSource {
        kind: MediaKind::Image,
        name: "shot.png".into(),
        src: props.src,
        reference: props.reference.as_deref().and_then(MediaReference::url),
        can_open_file: false,
        asset: props
            .asset
            .then(|| t3_client::preview::media_actions::MediaAsset {
                environment: t3_client::types::EnvironmentId("env".into()),
                resource: t3_contracts::assets::AssetResource::WorkspaceFile {
                    thread_id: t3_client::types::ThreadId("thread".into()),
                    path: t3_contracts::base_schemas::TrimmedNonEmptyString("shots/a.png".into()),
                },
            }),
    };
    let content = view().child(media_actions(
        source,
        MediaHost { can_read: true },
        None,
        text("Screenshot"),
    ));
    toast_provider(content, Position::BottomRight)
}

fn start_action(src: Option<&str>, reference: Option<&str>, asset: bool) -> Headless {
    let props = ActionProps {
        src: src.map(str::to_owned),
        reference: reference.map(str::to_owned),
        asset,
    };
    Headless::start(EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(DESKTOP.0), px(DESKTOP.1)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ..EngineConfig::new(Root::new::<ActionFixture>(move || props.clone()))
    })
    .expect("headless media actions")
}

fn save_folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("t3-media-save-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("folder");
    dir
}

fn run(app: &mut Headless, item: &str) {
    app.wait_for("Screenshot").expect("rendered");
    app.right_click("text:Screenshot").expect("open media menu");
    app.press(&format!("role:menuitem[{item}]")).expect(item);
}

fn suggested_names(app: &Headless) -> Vec<Option<String>> {
    app.screen()
        .file_requests()
        .iter()
        .filter_map(|request| match request {
            nsh_core::file_dialog::FileRequest::SaveDialog(dialog) => {
                Some(dialog.file_name.clone())
            }
            _ => None,
        })
        .collect()
}

#[test]
fn save_image_writes_only_the_path_the_dialog_chose_under_a_safe_suggested_name() {
    let dir = save_folder("ok");
    // The page's URL names a file that climbs out of any folder.
    let mut app = start_action(
        Some(&format!("data:image/png;base64,{PNG}")),
        Some("https://a.example/x/..%2F..%2F.bashrc"),
        false,
    );
    app.on_pick_save_path(Some(dir.join("chosen.png")))
        .expect("fake dialog");
    run(&mut app, "Save image");
    app.wait_for("Download started").expect("saved");
    assert_eq!(
        std::fs::read(dir.join("chosen.png")).expect("file"),
        png_bytes()
    );
    let names = suggested_names(&app);
    assert_eq!(names.len(), 1);
    let suggested = names[0].clone().expect("a suggested name");
    assert!(
        !suggested.contains(['/', '\\']) && !suggested.starts_with('.'),
        "{suggested}"
    );
    // Only the chosen file: no partial file is left beside it.
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .expect("folder")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("chosen.png")]);
    std::fs::remove_dir_all(dir).expect("clean");
}

#[test]
fn a_declined_save_writes_nothing_and_a_failed_one_says_why_in_the_ts_toast() {
    let dir = save_folder("fail");
    let mut app = start_action(Some(&format!("data:image/png;base64,{PNG}")), None, false);
    app.on_pick_save_path(None).expect("fake dialog");
    run(&mut app, "Save image");
    app.wait_until(
        "progress closed",
        std::time::Duration::from_secs(5),
        |screen| !screen.shows("Preparing image download…"),
    )
    .expect("progress closed");
    assert!(!app.screen().shows("Could not save image"));
    assert!(!app.screen().shows("Download started"));
    assert_eq!(std::fs::read_dir(&dir).expect("folder").count(), 0);
    // A folder with something in it where the file would go: the rename fails.
    std::fs::create_dir(dir.join("a.png")).expect("taken");
    std::fs::write(dir.join("a.png").join("x"), b"x").expect("not empty");
    app.on_pick_save_path(Some(dir.join("a.png")))
        .expect("fake dialog");
    run(&mut app, "Save image");
    app.wait_for("Could not save image")
        .expect("the TS failure title");
    assert!(!app.screen().shows("Download started"));
    std::fs::remove_dir_all(dir).expect("clean");
}

#[test]
fn copy_image_puts_the_png_on_the_clipboard() {
    let mut app = start_action(Some(&format!("data:image/png;base64,{PNG}")), None, false);
    run(&mut app, "Copy image");
    app.wait_for("Image copied").expect("copied");
    assert_eq!(
        app.screen().clipboard_image(),
        Some(format!("data:image/png;base64,{PNG}").as_str())
    );
}

#[test]
fn copy_image_refuses_what_is_not_a_bounded_still_raster() {
    let svg = "PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIG9ubG9hZD0iYWxlcnQoMSkiLz4=";
    let mut bomb = png_bytes();
    bomb[16..20].copy_from_slice(&65_535_u32.to_be_bytes());
    bomb[20..24].copy_from_slice(&65_535_u32.to_be_bytes());
    let bomb = t3_client::workspace::project_files::assets::preview_data_url("image/png", &bomb);
    for (src, message) in [
        (
            format!("data:image/png;base64,{svg}"),
            "This image could not be decoded for copying. Try saving it instead.",
        ),
        (
            bomb,
            "This image is too large or has no usable dimensions. Try saving it instead.",
        ),
        (
            "file:///etc/passwd".to_owned(),
            "This media is unavailable. Try reopening the preview.",
        ),
    ] {
        let mut app = start_action(Some(&src), None, false);
        run(&mut app, "Copy image");
        app.wait_for("Could not copy image").expect("refused");
        app.wait_for(message).expect(message);
        assert_eq!(app.screen().clipboard_image(), None, "{src}");
    }
}

#[test]
fn an_asset_is_read_through_the_client_first_and_within_the_copy_bound() {
    let _one = ASSET_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    ASSET_BYTES.reads.lock().expect("reads").clear();
    *ASSET_BYTES.bytes.lock().expect("bytes") = Some(Ok(png_bytes()));
    // The shown source is a web address; the asset is read instead.
    let mut app = start_action(Some("https://a.example/shown.png"), None, true);
    run(&mut app, "Copy image");
    app.wait_for("Image copied").expect("copied");
    let reads = ASSET_BYTES.reads.lock().expect("reads").clone();
    assert_eq!(reads.len(), 1);
    assert!(
        matches!(
            &reads[0].0,
            t3_client::preview::media_bytes::MediaRead::Asset(_)
        ),
        "{reads:?}"
    );
    assert_eq!(
        reads[0].1,
        t3_client::preview::media_bytes::MAX_COPIED_IMAGE_BYTES
    );
    // The client's refusal reaches the reader as the action's error.
    *ASSET_BYTES.bytes.lock().expect("bytes") =
        Some(Err("This media is too large to save or copy here.".into()));
    run(&mut app, "Save image");
    app.wait_for("Could not save image").expect("refused");
    app.wait_for("This media is too large to save or copy here.")
        .expect("why");
    assert!(
        suggested_names(&app).is_empty(),
        "no dialog for bytes never read"
    );
}

#[cfg(unix)]
#[test]
fn a_save_over_a_link_replaces_the_link_and_never_writes_through_it() {
    let dir = save_folder("link");
    let outside = save_folder("link-target");
    std::fs::write(outside.join("secret"), b"keep").expect("target");
    std::os::unix::fs::symlink(outside.join("secret"), dir.join("chosen.png")).expect("link");
    let mut app = start_action(Some(&format!("data:image/png;base64,{PNG}")), None, false);
    app.on_pick_save_path(Some(dir.join("chosen.png")))
        .expect("fake dialog");
    run(&mut app, "Save image");
    app.wait_for("Download started").expect("saved");
    assert_eq!(
        std::fs::read(outside.join("secret")).expect("target"),
        b"keep"
    );
    let saved = std::fs::symlink_metadata(dir.join("chosen.png")).expect("saved");
    assert!(saved.file_type().is_file(), "a file, not the link");
    assert_eq!(
        std::fs::read(dir.join("chosen.png")).expect("file"),
        png_bytes()
    );
    std::fs::remove_dir_all(dir).expect("clean");
    std::fs::remove_dir_all(outside).expect("clean");
}

#[test]
fn save_and_copy_wait_while_an_action_still_runs() {
    let _one = ASSET_TESTS.lock().unwrap_or_else(|e| e.into_inner());
    ASSET_BYTES
        .hang
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let mut app = start_action(None, None, true);
    run(&mut app, "Copy image");
    app.wait_for("Copying image…").expect("running");
    app.right_click("text:Screenshot").expect("reopen");
    for item in ["Copy image", "Save image"] {
        let pressed = app.press(&format!("role:menuitem[{item}]"));
        assert!(
            pressed
                .as_ref()
                .is_err_and(|error| error.contains("disabled")),
            "{item}: {pressed:?}"
        );
    }
    ASSET_BYTES
        .hang
        .store(false, std::sync::atomic::Ordering::SeqCst);
}
