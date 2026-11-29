//! Headless About tests through the settings shell.

use t3_ui::state::nav::SettingsPage;

use crate::{set_shell::start, support::DESKTOP};

#[test]
fn about_shows_the_application_version_and_links_to_licenses() {
    let mut app = start(DESKTOP, SettingsPage::About);
    app.wait_for(&format!(
        "text:{}",
        option_env!("T3_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
    ))
    .expect("application version");
    app.wait_for(&format!("text:{}", env!("T3_BUILD_TARGET")))
        .expect("build target");
    app.press("role:button[View licenses]")
        .expect("licenses link");
    app.wait_for("Route open-source-licenses")
        .expect("opened licenses");
}
