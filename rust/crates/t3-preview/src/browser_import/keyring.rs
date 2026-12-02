//! The desktop keyring, through the same helper the TypeScript desktop app ships.
//!
//! `native/browser-secret/main.c` searches libsecret for the item Chromium stored under
//! `application=<name>` and prints its secret, with nothing else, to stdout. Its exit codes carry
//! the failure: 2 the key is missing, 3 the keyring is locked or the user declined, anything else
//! unavailable. libsecret keeps its own unlock prompt, so the wait is untimed.
use super::{decrypt::KeyFailure, importer::Keyring};
use std::{
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
};

/// A keyring secret is a short random string; more than this is not one.
const MAX_SECRET_BYTES: u64 = 4096;

const KEY_MISSING: i32 = 2;
const KEY_LOCKED: i32 = 3;

pub struct HelperKeyring {
    helper: Option<PathBuf>,
}

impl HelperKeyring {
    pub fn new(helper: Option<PathBuf>) -> Self {
        Self { helper }
    }
}

impl Keyring for HelperKeyring {
    fn secret(&self, application: &str) -> Result<Option<String>, KeyFailure> {
        // No helper means no keyring to ask; `v10` records do not need one.
        let helper = self
            .helper
            .as_ref()
            .ok_or(KeyFailure::KeychainUnavailable)?;
        let mut child = Command::new(helper)
            .arg(application)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| KeyFailure::KeychainUnavailable)?;
        let mut stdout = Vec::new();
        let read = child
            .stdout
            .take()
            .map(|pipe| pipe.take(MAX_SECRET_BYTES + 1).read_to_end(&mut stdout));
        let status = child.wait().map_err(|_| KeyFailure::KeychainUnavailable)?;
        if !matches!(read, Some(Ok(_))) {
            return Err(KeyFailure::KeychainUnavailable);
        }
        match status.code() {
            Some(0) => {
                if stdout.is_empty() {
                    return Err(KeyFailure::KeychainItemMissing);
                }
                if stdout.len() as u64 > MAX_SECRET_BYTES {
                    return Err(KeyFailure::KeychainUnavailable);
                }
                String::from_utf8(stdout)
                    .map(Some)
                    .map_err(|_| KeyFailure::KeychainUnavailable)
            }
            Some(KEY_MISSING) => Err(KeyFailure::KeychainItemMissing),
            Some(KEY_LOCKED) => Err(KeyFailure::NeedsKeychainApproval),
            _ => Err(KeyFailure::KeychainUnavailable),
        }
    }
}
