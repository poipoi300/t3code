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
        reference: Some(MediaReference::File {
            path: "C:/repo/shots/shot.png".into(),
            relative_path: Some("shots/shot.png".into()),
        }),
        can_open_file: true,
    };
    let content = view()
        .child(media_actions(
            source,
            MediaHost {
                can_read: props.can_read,
                ..Default::default()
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
