//! The standalone archive route uses the same scoped archive as settings.

use nsh_core::prelude::*;
use t3_client::{composition::ClientRuntime, platform::Platform};

use super::settings::shell;
use crate::state::nav::SettingsPage;

pub fn screen() -> AnyElement {
    if let Some(client) = crate::runtime::rt().backend().client() {
        screen_for(&client)
    } else {
        shell::screen(SettingsPage::Archived)
    }
}

/// Mount the standalone route over a client runtime.
pub fn screen_for<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> AnyElement {
    shell::screen_for(SettingsPage::Archived, client)
}
