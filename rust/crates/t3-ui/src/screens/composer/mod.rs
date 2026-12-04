//! Rich composer lane (CMP-*). Replaces `thread::composer` when CMP-EDITOR-1 lands.

pub mod attachments;
pub mod banners;
pub mod chips;
pub(crate) mod controls;
pub mod drafts;
pub mod editor;
pub mod keys;
mod language_picker;
pub mod model_picker;
pub mod questions;
pub mod send;
pub mod stash;
pub mod suggestions;
pub mod thread_drag;
pub mod voice;
