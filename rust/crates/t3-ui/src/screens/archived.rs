//! The standalone archive route uses the same scoped archive as settings.

use nsh_core::prelude::*;

pub fn screen() -> AnyElement {
    super::settings::shell::screen(crate::state::nav::SettingsPage::Archived)
}
