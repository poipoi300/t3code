//! Focus contract of the terminal surface mounted by the drawer.

use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use t3_ui::{
    keys::bindings::{Keybindings, bindings_host},
    screens::terminal::emulator::{TerminalSurface, terminal_surface},
};

#[component]
fn Fixture() -> impl IntoElement {
    let keys = Keybindings::attach(
        t3_client::ClientStore::default(),
        signal(vec![]),
        signal(None),
    );
    provide_context(keys);
    let shortcuts = super::sh_keys::register_editable_focus_probe(keys);
    let surface = TerminalSurface::default();
    let focus = surface.clone();
    view()
        .size_full()
        .child(
            nsh_base::button()
                .accessibility_label("Focus terminal")
                .on_press(move || {
                    assert!(focus.focus(), "mounted terminal");
                })
                .child(text(String::from("Focus terminal"))),
        )
        .child(text(move || {
            format!("Shortcut presses {}", shortcuts.get())
        }))
        .child(
            view()
                .h(px(200.0))
                .child(terminal_surface(surface, "Terminal".into())),
        )
        .child(t3_ui::screens::settings::appearance::terminal_font_preview(
            String::new,
            || 14.0,
        ))
        .child(bindings_host(keys))
}

#[test]
fn editable_focus_terminal_surface() {
    let _fixture = super::sh_keys::NSH_FIXTURES
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        ..EngineConfig::new(Root::of::<Fixture>())
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("terminal fixture");
    app.wait_for("Shortcut presses 0").expect("mounted");
    app.press_key("x").expect("unfocused shortcut");
    app.wait_for("Shortcut presses 1")
        .expect("shortcut fired outside terminal");
    app.press("role:button[Focus terminal]")
        .expect("focus emulator");
    app.press_keys(&["x", "z", "2"])
        .expect("type into emulator");
    assert!(app.shows("Shortcut presses 1"));
    app.press("label:Terminal font preview")
        .expect("focus the Appearance preview");
    app.press_keys(&["x", "z", "2"])
        .expect("type into the font preview");
    assert!(app.shows("Shortcut presses 1"));
}
