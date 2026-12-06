//! Terminal lane (TERM-*).

pub(crate) mod dock;
pub mod drawer;
pub mod emulator;
pub mod input;
pub mod session;

#[cfg(not(target_arch = "wasm32"))]
#[cfg(test)]
mod drawer_tests;
