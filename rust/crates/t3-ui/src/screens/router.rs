//! Route to screen. Frozen: the integrator edits it. Every route calls the screen function of the
//! package that owns it; a package that has not landed shows `ui::placeholder::not_built`.

use nsh_core::prelude::*;

use super::{
    add_project, agent, archived, connect, guest, home, new_thread, not_found, onboarding,
    project_link, pull_requests, search, settings, thread, usage,
};
use crate::state::nav::{Route, ThreadPanel};
use crate::state::url::UrlState;
use crate::ui::placeholder::not_built;

pub fn screen(route: &Route) -> AnyElement {
    let urls = use_context::<UrlState>();
    match route {
        Route::Home => home::screen(),
        Route::NewThread | Route::NotFound(_) if urls.is_some() => crate::state::url::screen(route),
        Route::NewThread => new_thread::screen(None),
        Route::Draft(id) => new_thread::screen(Some(id)),
        Route::Thread(key) => {
            if let Some(urls) = urls {
                urls.bind_diff_panel(super::panel::workspace_panel_host());
            }
            thread::screen(key.clone())
        }
        Route::ThreadPanel(_, panel) => not_built(match panel {
            ThreadPanel::Files => "Files",
            ThreadPanel::Diff => "Diff",
            ThreadPanel::Terminal => "Terminal",
            ThreadPanel::Browser => "Browser",
            ThreadPanel::Device => "Device",
            ThreadPanel::PullRequest => "Pull request",
        }),
        // The history service resolves this link (including its query) and replaces the entry.
        Route::ProjectLink(_) if urls.is_some() => view().into_element(),
        Route::ProjectLink(key) => project_link::screen(key),
        Route::AddProject => add_project::screen(),
        Route::PullRequests => pull_requests::list::screen(),
        Route::Usage => usage::screen(),
        Route::Archived => archived::screen(),
        Route::Search => search::screen(),
        Route::Settings(page) => settings::shell::screen(*page),
        Route::Welcome => onboarding::welcome::screen(),
        Route::Pair | Route::Connect => connect::screen(),
        Route::ConnectAgent | Route::ApproveAgent => agent::screen(),
        Route::Guest => guest::screen(),
        Route::NotFound(path) => not_found::screen(path),
    }
}
