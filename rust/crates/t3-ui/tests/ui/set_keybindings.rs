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

#[test]
fn editor_refuses_reserved_and_unparseable_shortcuts() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    app.type_text("label:Search keybindings", "sidebar.toggle")
        .expect("find shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit");
    app.press("role:button[Record shortcut]").expect("record");
    app.press_key("ctrl+q").expect("reserved shortcut");
    app.wait_for("text:/reserved/").expect("recording warning");
    assert!(
        app.screen()
            .accessibility_state("role:button[Save]")
            .expect("save button")
            .disabled
    );
    app.press_key("escape").expect("leave recording");
    for (input, warning) in [
        ("Ctrl+Q", "reserved"),
        ("Alt+F4", "reserved"),
        ("F11", "reserved"),
        ("mod+banana", "unknown key"),
        ("f0", "unknown key"),
        ("f25", "unknown key"),
    ] {
        app.clear("label:Shortcut").expect("clear shortcut");
        app.type_text("label:Shortcut", input)
            .expect("enter shortcut");
        app.wait_for(&format!("text:/{warning}/"))
            .expect("validation message");
        assert!(
            app.screen()
                .accessibility_state("role:button[Save]")
                .expect("save button")
                .disabled
        );
    }
}

#[test]
fn editing_an_overlong_shortcut_or_when_shows_a_length_warning() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    app.type_text("label:Search keybindings", "sidebar.toggle")
        .expect("find shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit");
    app.type_text("label:Shortcut", &"a".repeat(65))
        .expect("long key");
    app.wait_for("text:/64 characters/")
        .expect("shortcut limit");
    app.clear("label:Shortcut").expect("clear shortcut");
    app.type_text("label:Shortcut", "Ctrl+Shift+B")
        .expect("valid key");
    app.type_text("label:When expression", &"a".repeat(257))
        .expect("long condition");
    app.wait_for("text:/256 characters/")
        .expect("condition limit");
}

#[test]
fn escape_clears_a_keybinding_search_and_dismisses_an_inline_edit() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    let search = "label:Search keybindings";
    app.type_text(search, "does-not-match").expect("search");
    app.wait_for("No keybindings match your search.")
        .expect("no results");
    app.press_key("escape").expect("clear search");
    app.wait_for("text:Sidebar: Toggle")
        .expect("the settings page remains open");
    app.type_text(search, "sidebar.toggle")
        .expect("find an editable row");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit");
    app.type_text("label:Shortcut", "Ctrl+Shift+B")
        .expect("focus shortcut");
    app.press_key("escape").expect("cancel inline edit");
    assert!(!app.screen().shows("Record shortcut"));
    app.wait_for(search).expect("settings remains open");
}

#[test]
fn editable_focus_keybinding_search() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    super::sh_keys::expect_editable_focus_text(&mut app, "label:Search keybindings");
    assert!(app.screen().shows("Shortcut presses 0"));
}

#[test]
fn editable_focus_keybinding_expression() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    app.type_text("label:Search keybindings", "sidebar.toggle")
        .expect("find shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit shortcut");
    super::sh_keys::expect_editable_focus_text(&mut app, "label:When expression");
    assert!(app.screen().shows("Shortcut presses 0"));
}

#[test]
fn editable_focus_keybinding_manual_shortcut_and_recorder() {
    let mut app = start_connected(DESKTOP, SettingsPage::Keybindings, Remote::default());
    app.type_text("label:Search keybindings", "sidebar.toggle")
        .expect("find shortcut");
    app.press("role:button[Edit Sidebar: Toggle shortcut]")
        .expect("edit shortcut");
    super::sh_keys::expect_editable_focus_text(&mut app, "label:Shortcut");
    app.press("role:button[Record shortcut]").expect("record");
    app.press_key("z").expect("record the global shortcut key");
    assert_eq!(app.screen().input_text("label:Shortcut"), Ok(Some("z")));
    assert!(app.screen().shows("Shortcut presses 0"));
}
