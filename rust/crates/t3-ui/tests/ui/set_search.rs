//! SET-SEARCH: headless tests of the settings nav search, over the client's search table.

use nsh_core::prelude::{px, size};
use t3_ui::state::nav::SettingsPage;

use crate::set_shell::start;
use crate::support::{DESKTOP, PHONE};

#[test]
fn a_search_lists_matching_rows_and_a_result_opens_its_page() {
    let mut app = start(DESKTOP, SettingsPage::Chat);
    app.wait_for("Follow-ups").expect("chat page");
    app.type_text("role:combobox[Search settings]", "delete conf")
        .expect("search typed");
    app.wait_for("role:option[Delete confirmation]")
        .expect("ranked result");
    // The nav sections give way to the results while searching.
    assert!(!app.screen().shows("Agents"));
    app.press("role:option[Delete confirmation]")
        .expect("open result");
    app.wait_for("Route general")
        .expect("navigated to the row's page");
    app.wait_for("Confirmations").expect("general page");
}

#[test]
fn a_search_without_matches_says_so_and_clearing_restores_the_nav() {
    let mut app = start(DESKTOP, SettingsPage::General);
    app.type_text("role:combobox[Search settings]", "zzz-no-match")
        .expect("search typed");
    app.wait_for("No settings found").expect("empty state");
    app.press("role:button[Clear settings search]")
        .expect("clear");
    app.wait_for("Agents").expect("sections back");
}

#[test]
fn a_result_whose_scope_is_not_selected_shows_the_owning_scopes_instead_of_the_page() {
    let mut app = start(DESKTOP, SettingsPage::General);
    app.type_text("role:combobox[Search settings]", "project overview")
        .expect("search typed");
    app.press("role:option[Project overview]")
        .expect("open result");
    app.wait_for("Route projects").expect("the row's page");
    app.wait_for("Project overview is not available for the selected target. Choose its owning scope to continue.")
        .expect("the scope notice replaces the page");
}

#[test]
fn a_jump_to_a_folded_row_opens_its_advanced_section_on_the_other_page() {
    let mut app = start(DESKTOP, SettingsPage::General);
    app.type_text("role:combobox[Search settings]", "skills slash")
        .expect("search typed");
    app.press("role:option[Show skills in slash menu]")
        .expect("open result");
    app.wait_for("Route chat").expect("the row's page");
    app.wait_for("role:switch[Show skills in slash menu]")
        .expect("the fold opened for the target");
}

#[test]
fn a_same_page_result_reveals_an_already_laid_out_row() {
    let mut app = start(DESKTOP, SettingsPage::General);
    app.wait_for("id:delete-confirmation")
        .expect("row already mounted");
    app.set_viewport(size(px(DESKTOP.0), px(500.0)))
        .expect("short settings viewport");
    app.type_text("role:combobox[Search settings]", "delete conf")
        .expect("search typed");
    app.clear_commands();
    app.press("role:option[Delete confirmation]")
        .expect("open result");
    expect_reveal(&mut app, "id:delete-confirmation");
}

#[test]
fn a_phone_result_reveals_the_row_after_cross_page_navigation() {
    let mut app = start(PHONE, SettingsPage::Chat);
    app.set_viewport(size(px(PHONE.0), px(600.0)))
        .expect("short settings viewport");
    app.press("role:button[Search settings]")
        .expect("open compact search");
    app.type_text("role:combobox[Search settings]", "delete conf")
        .expect("search typed");
    app.clear_commands();
    app.press("role:option[Delete confirmation]")
        .expect("open result");
    app.wait_for("Route general").expect("the destination page");
    expect_reveal(&mut app, "id:delete-confirmation");
}

pub(super) fn expect_reveal(app: &mut nsh_testing::Headless, selector: &str) {
    app.wait_until(
        "the search target scrolls and focuses",
        std::time::Duration::from_secs(3),
        |screen| {
            let (Ok(target), Ok(scroll)) =
                (screen.id(selector), screen.id("id:settings-page-content"))
            else {
                return false;
            };
            let commands = screen.commands();
            commands
                .iter()
                .any(|(id, command)| *id == target && matches!(command, nsh_core::Command::Focus))
                && commands.iter().any(|(id, command)| {
                    *id == scroll && matches!(command, nsh_core::Command::ScrollTo { .. })
                })
        },
    )
    .expect("settings search reveals the target");
}
