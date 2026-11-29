//! Headless keybinding settings tests through the connected client.

use t3_ui::state::nav::SettingsPage;

use crate::{
    set_shell::{Remote, ReviewFixture, start_connected, start_connected_with},
    support::DESKTOP,
};

#[test]
fn records_a_conflict_and_allows_cancelling_the_edit() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    let search = "label:Search keybindings";
    app.wait_for(search).expect("keybinding search");
    app.type_text(search, "sidebar.toggle")
        .expect("find the sidebar shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit shortcut");
    app.press("role:button[Record shortcut]")
        .expect("begin recording");
    app.press_key("escape").expect("cancel recording only");
    app.wait_for("role:button[Record shortcut]")
        .expect("editor stays open");
    app.press("role:button[Record shortcut]")
        .expect("record again");
    app.press_key("ctrl+k")
        .expect("record an existing shortcut");
    app.wait_for("text:/Conflicts with Command Palette/")
        .expect("conflict warning");
    assert!(app.screen().shows("Palette presses 0"));
    app.press("role:button[Cancel]").expect("discard the edit");
    assert!(!app.screen().shows("Conflicts with Command Palette: Toggle"));
    app.press_key("ctrl+k").expect("dispatch after recording");
    app.wait_for("Palette presses 1")
        .expect("normal shortcuts resume");
}

#[test]
fn saved_shortcut_loads_from_the_environment_again_and_can_be_reset() {
    let mut app = start_connected_with(
        DESKTOP,
        SettingsPage::Keybindings,
        Remote::default(),
        ReviewFixture::Keybindings,
    );
    let search = "label:Search keybindings";
    app.type_text(search, "sidebar.toggle")
        .expect("find shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit");
    app.press("role:button[Record shortcut]").expect("record");
    app.press_key("ctrl+k").expect("record conflict");
    app.wait_for("text:/Conflicts with Command Palette/")
        .expect("warning is advisory");
    app.press("role:button[Save]").expect("keep the conflict");
    app.press_key("ctrl+shift+y")
        .expect("save the RPC result and reload config");
    app.wait_for("text:Ctrl+K").expect("saved binding reloaded");
    app.press("role:button[Reset to default]").expect("reset");
    app.press_key("ctrl+shift+y")
        .expect("apply reset and reload config");
    app.wait_for("text:Ctrl+B").expect("default restored");
    assert!(!app.screen().shows("Reset to default"));
}
