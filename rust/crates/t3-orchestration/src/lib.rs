//! Native orchestration server core. This crate does not target wasm32-unknown-unknown.
// A closed stdout or stderr makes `print!` and `eprint!` panic, which kills the task that called
// them. Server code logs through `tracing` or writes with a result it ignores.
#![cfg_attr(not(test), deny(clippy::print_stdout, clippy::print_stderr))]
pub mod adapters;
pub mod api;
mod assistant_citations;
mod composer_context;
pub mod composition;
pub mod decision;
pub mod effects;
pub mod error;
pub mod native_history;
pub mod ports;
pub mod projections;
pub mod provider;
pub mod runtime;
pub mod stores;
pub mod testing;
pub mod transport;
