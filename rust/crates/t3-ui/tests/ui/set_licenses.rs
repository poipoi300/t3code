//! Headless tests of licenses bundled with the client.

use t3_ui::state::nav::SettingsPage;

use crate::{set_shell::start, support::DESKTOP};

#[test]
fn licenses_list_contains_resolved_rust_dependencies() {
    let mut app = start(DESKTOP, SettingsPage::Licenses);
    app.wait_for("label:Search open-source licenses")
        .expect("license search");
    app.type_text("label:Search open-source licenses", "qrcodegen 1.8")
        .expect("search by name and version");
    let notice = "role:button[/^qrcodegen /]";
    app.press(notice).expect("open the qrcodegen notice");
    app.wait_for("text:/Copyright.*Project Nayuki/")
        .expect("show the published copyright notice");
    app.wait_for("text:/Permission is hereby granted/")
        .expect("show the MIT permission");
    app.wait_for("text:/without warranty/")
        .expect("show the MIT disclaimer");
    app.wait_for("role:button[View project source]")
        .expect("link to the upstream attribution");
    assert!(!app.screen().shows("<copyright holders>"));
    app.type_text("label:Search open-source licenses", "unmatched")
        .expect("focus the in-page search");
    app.press_key("escape").expect("clear the search");
    app.wait_for("text:/^\\d+ notices$/")
        .expect("the full license list remains open");
}
