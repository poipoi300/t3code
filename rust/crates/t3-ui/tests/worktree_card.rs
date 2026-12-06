//! Headless coverage of worktree setup and context compaction states.

#![cfg(not(target_arch = "wasm32"))]

#[allow(dead_code)]
#[path = "ui/support.rs"]
mod support;
#[path = "ui/tl_rows_compaction.rs"]
mod tl_rows_compaction;
#[path = "ui/tl_rows_worktree_setup.rs"]
mod tl_rows_worktree_setup;
