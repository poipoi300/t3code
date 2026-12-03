//! Chromium's Linux cookie encryption (OSCrypt), as `ChromiumCookies.ts` and `ChromiumKeys.ts`.
//!
//! `v10` records use a key derived from the fixed passphrase `peanuts`; `v11` records use a key
//! derived from the secret Chromium keeps in the desktop keyring. Both are AES-128-CBC with a
//! fixed IV of sixteen spaces. Chromium 127+ (schema 24) binds the plaintext to its host with a
//! SHA-256 prefix.
use aes::Aes128;
use cbc::cipher::{BlockDecryptMut, KeyIvInit, block_padding::Pkcs7};
use sha2::{Digest, Sha256};
use std::num::NonZeroU32;

const KEY_SALT: &[u8] = b"saltysalt";
const KEY_LENGTH: usize = 16;
const LINUX_ITERATIONS: u32 = 1;
const LINUX_FALLBACK_PASSPHRASE: &[u8] = b"peanuts";
const IV: [u8; 16] = [0x20; 16];
/// Schema version from which the host hash prefixes the plaintext.
const DOMAIN_BOUND_SCHEMA: i64 = 24;

pub type Key = [u8; KEY_LENGTH];

pub fn derive_key(passphrase: &[u8]) -> Key {
    let mut key = [0u8; KEY_LENGTH];
    ring::pbkdf2::derive(
        ring::pbkdf2::PBKDF2_HMAC_SHA1,
        NonZeroU32::new(LINUX_ITERATIONS).unwrap_or(NonZeroU32::MIN),
        KEY_SALT,
        passphrase,
        &mut key,
    );
    key
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyFailure {
    /// The keyring is locked, or the user declined or cancelled its prompt.
    NeedsKeychainApproval,
    KeychainItemMissing,
    KeychainUnavailable,
}

#[derive(Default)]
pub struct KeyMaterial {
    pub cbc_v10: Option<Key>,
    pub cbc_v11: Option<Key>,
    pub cbc_v11_failure: Option<KeyFailure>,
    /// Some Linux clients encrypt with an empty passphrase (crbug.com/1195256).
    pub cbc_empty: Option<Key>,
}

impl KeyMaterial {
    /// `v10` always has the fallback key; a keyring secret additionally unlocks `v11`.
    pub fn linux(keyring: Result<Option<String>, KeyFailure>) -> Self {
        let (cbc_v11, cbc_v11_failure) = match keyring {
            Ok(Some(secret)) => (Some(derive_key(secret.as_bytes())), None),
            Ok(None) => (None, None),
            Err(failure) => (None, Some(failure)),
        };
        Self {
            cbc_v10: Some(derive_key(LINUX_FALLBACK_PASSPHRASE)),
            cbc_v11,
            cbc_v11_failure,
            cbc_empty: Some(derive_key(b"")),
        }
    }
}

fn strip_domain_binding(plaintext: &[u8], host_key: &str, schema_version: i64) -> Option<Vec<u8>> {
    if schema_version < DOMAIN_BOUND_SCHEMA {
        return Some(plaintext.to_vec());
    }
    let hash = Sha256::digest(host_key.as_bytes());
    (plaintext.len() >= 32 && plaintext[..32] == hash[..]).then(|| plaintext[32..].to_vec())
}

fn decrypt_cbc(payload: &[u8], key: &Key, host_key: &str, schema_version: i64) -> Option<String> {
    let plaintext = cbc::Decryptor::<Aes128>::new(key.into(), &IV.into())
        .decrypt_padded_vec_mut::<Pkcs7>(payload)
        .ok()?;
    let stripped = strip_domain_binding(&plaintext, host_key, schema_version)?;
    Some(String::from_utf8_lossy(&stripped).into_owned())
}

/// The plaintext of one cookie value, or `None` when it cannot be decrypted with the keys held.
pub fn decrypt_value(
    encrypted: &[u8],
    keys: &KeyMaterial,
    host_key: &str,
    schema_version: i64,
) -> Option<String> {
    if encrypted.is_empty() {
        return Some(String::new());
    }
    let attempt = |primary: &Option<Key>| {
        let payload = &encrypted[3..];
        let primary = primary.as_ref()?;
        decrypt_cbc(payload, primary, host_key, schema_version).or_else(|| {
            keys.cbc_empty
                .as_ref()
                .and_then(|empty| decrypt_cbc(payload, empty, host_key, schema_version))
        })
    };
    // A value shorter than a prefix is plaintext, as `decryptChromiumValue` reads it.
    if encrypted.starts_with(b"v10") {
        attempt(&keys.cbc_v10)
    } else if encrypted.starts_with(b"v11") {
        attempt(&keys.cbc_v11)
    } else {
        // No version prefix: stored in the clear.
        let stripped = strip_domain_binding(encrypted, host_key, schema_version)?;
        Some(String::from_utf8_lossy(&stripped).into_owned())
    }
}
