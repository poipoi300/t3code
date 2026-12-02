#![allow(clippy::unwrap_used)]
//! Browser import: discovery, confinement, locks, readers and the import itself, against
//! fixture profile trees in temp directories.
mod confinement;
mod discovery;
mod import;
mod keyring;
mod locks;
mod profile_sink;
mod readers;
mod support;
