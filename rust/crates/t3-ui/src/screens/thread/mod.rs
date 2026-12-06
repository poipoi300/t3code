//! `/$environmentId/$threadId`: one thread, in PNL-HOST's workspace.

mod banner_lane;
pub mod blocks;
pub(in crate::screens) mod citation_editor;
mod citations;
pub mod composer;
pub mod find;
pub mod guest_pending;
pub mod header;
pub mod markdown;
pub mod minimap;
mod now;
pub mod rewind;
pub mod rows;
pub mod selection;
pub mod subagents;
pub mod timeline;
pub mod viewport;

use nsh_core::prelude::*;
use t3_client::types::ThreadKey;

/// PNL-HOST's thread parent: header, timeline, composer, details card and workspace panels, with
/// the thread's open/close demand.
pub fn screen(key: ThreadKey) -> AnyElement {
    // The header's "New thread in {project}" navigates through the client from this thread.
    if let Some(client) = crate::runtime::rt().backend().client() {
        provide_context(
            crate::runtime::services::thread_ops::thread_header_navigation(&client, key.clone()),
        );
    }
    crate::screens::panel::diff::restore_fresh_link(&key);
    citations::provide_thread_citations(key.clone());
    crate::screens::panel::thread_workspace(key).into_element()
}

/// The timeline footer and pinned banner both use the thread client's live bindings.
#[derive(Clone)]
struct ActivitySurfaces {
    now: std::rc::Rc<dyn Fn(ThreadKey) -> AnyElement>,
    banners: std::rc::Rc<dyn Fn(ThreadKey) -> AnyElement>,
}

impl ActivitySurfaces {
    fn new<P: t3_client::platform::Platform + Clone + 'static>(
        client: t3_client::composition::ClientRuntime<P>,
    ) -> Self {
        let banners = client.clone();
        Self {
            now: std::rc::Rc::new(move |key| now::thread_now_with_client(client.clone(), key)),
            banners: std::rc::Rc::new(move |key| {
                banner_lane::chat_banner_lane(banners.clone(), key)
            }),
        }
    }

    fn get() -> Option<Self> {
        use_context::<Self>().or_else(|| crate::runtime::rt().backend().client().map(Self::new))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod activity_tests;
