//! The right panel's diff view without the drawing: DiffPanel.tsx's selection, queries and
//! file facts, diffPanelStore.ts's session state, and the changed-file kinds it filters by.
pub mod changed_file_kind;
pub mod comments;
pub mod files;
mod lazy;
pub mod logic;
mod service;
pub mod tool_call;
pub mod tree;
pub use lazy::{FilePatchStatus, FilePatchesView};
pub use service::{
    BaseRefChoice, BaseRefTarget, BranchCommitsView, DiffPanelService, DiffPanelSnapshot,
    DiffPanelState, FileChangeDetail, ShownFiles,
};
