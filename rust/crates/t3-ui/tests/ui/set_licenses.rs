//! Headless tests of licenses bundled with the client.

use t3_ui::state::nav::SettingsPage;

use crate::{set_shell::start, support::DESKTOP};

#[test]
fn licenses_list_contains_resolved_rust_dependencies() {
    let mut app = start(DESKTOP, SettingsPage::Licenses);
    app.wait_for("label:Search open-source licenses")
        .expect("license search");
    app.type_text("label:Search open-source licenses", "qrcodegen")
        .expect("search for a direct dependency");
    let notice = "role:button[/^qrcodegen /]";
    app.press(notice).expect("open published qrcodegen license");
    app.wait_for("text:/Permission is hereby granted/")
        .expect("notice text comes from the MIT license");
}
