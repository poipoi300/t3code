//! Importing cookies from the browsers installed on this machine.
//!
//! `apps/desktop/src/preview/BrowserImport/` is the specification. This module is native-only
//! and Linux-only for now: macOS Keychain and Safari come with the Apple pass.
//!
//! Safety properties, each with a test:
//! * discovery reads only the known browser roots, and nothing below them is a symlink, a `..`
//!   or an absolute path ([`confine`]);
//! * a source database is copied under a size limit and read from the copy ([`cookies`]);
//! * a running browser (a held profile lock) blocks the import ([`lock`]);
//! * the destination is an isolated profile that the importer checks before it writes
//!   ([`importer`]), and only one import runs at a time;
//! * cookie values never reach a log, an error or a result: they have no `Display`, `Debug`
//!   hides them, and errors carry closed reasons only.
pub mod confine;
pub mod cookies;
pub mod decrypt;
pub mod discovery;
pub mod importer;
pub mod keyring;
pub mod lock;
pub mod profile_sink;
pub mod sources;
