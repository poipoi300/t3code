//! The libsecret helper protocol, with scripts standing in for the helper.
use std::os::unix::fs::PermissionsExt;
use t3_preview::browser_import::{decrypt::KeyFailure, importer::Keyring, keyring::HelperKeyring};

/// Runs `body` as the helper. The script is passed to `/bin/sh` as its "application" argument, so
/// the freshly written file is read, never executed (another thread's fork can briefly keep a new
/// executable busy and fail the exec with ETXTBSY).
struct Script(std::path::PathBuf, HelperKeyring);
fn helper(dir: &tempfile::TempDir, body: &str) -> Script {
    let path = dir.path().join("helper.sh");
    std::fs::write(&path, format!("{body}\n")).expect("script");
    Script(path, HelperKeyring::new(Some("/bin/sh".into())))
}
impl Script {
    fn secret(&self, _application: &str) -> Result<Option<String>, KeyFailure> {
        self.1.secret(&self.0.to_string_lossy())
    }
}

#[test]
fn the_secret_is_stdout_exactly_with_no_trimming() {
    let dir = tempfile::tempdir().expect("dir");
    let keyring = helper(&dir, "printf '%s' \"secret with space \"");
    assert_eq!(
        keyring.secret("chrome"),
        Ok(Some("secret with space ".into()))
    );
}

#[test]
fn the_application_name_is_the_only_argument() {
    // An executable helper, as shipped. A fork in another test can hold a new file busy for a
    // moment (ETXTBSY), which reads as unavailable; only that outcome is retried.
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("helper");
    std::fs::write(&path, "#!/bin/sh\n[ \"$#\" = 1 ] && printf '%s' \"$1\"\n").expect("script");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    let keyring = HelperKeyring::new(Some(path));
    let mut answer = keyring.secret("msedge");
    for _ in 0..20 {
        if answer != Err(KeyFailure::KeychainUnavailable) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        answer = keyring.secret("msedge");
    }
    assert_eq!(answer, Ok(Some("msedge".into())));
}

#[test]
fn exit_codes_map_to_missing_locked_and_unavailable() {
    let dir = tempfile::tempdir().expect("dir");
    assert_eq!(
        helper(&dir, "exit 2").secret("chrome"),
        Err(KeyFailure::KeychainItemMissing)
    );
    assert_eq!(
        helper(&dir, "exit 3").secret("chrome"),
        Err(KeyFailure::NeedsKeychainApproval)
    );
    assert_eq!(
        helper(&dir, "exit 4").secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
    assert_eq!(
        helper(&dir, "exit 64").secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
    assert_eq!(
        helper(&dir, "kill -9 $$").secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
}

#[test]
fn success_with_no_secret_is_a_missing_key() {
    let dir = tempfile::tempdir().expect("dir");
    assert_eq!(
        helper(&dir, "exit 0").secret("chrome"),
        Err(KeyFailure::KeychainItemMissing)
    );
}

#[test]
fn a_secret_that_is_not_text_or_is_oversized_is_unavailable() {
    let dir = tempfile::tempdir().expect("dir");
    assert_eq!(
        helper(&dir, "printf '\\377\\376'").secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
    assert_eq!(
        helper(&dir, "head -c 10000 /dev/zero | tr '\\0' a").secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
}

#[test]
fn a_missing_or_absent_helper_is_unavailable() {
    assert_eq!(
        HelperKeyring::new(None).secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
    let dir = tempfile::tempdir().expect("dir");
    let missing = HelperKeyring::new(Some(dir.path().join("nope")));
    assert_eq!(
        missing.secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
    // A helper that cannot run at all is the same.
    let not_executable = dir.path().join("plain");
    std::fs::write(&not_executable, "text").expect("file");
    assert_eq!(
        HelperKeyring::new(Some(not_executable)).secret("chrome"),
        Err(KeyFailure::KeychainUnavailable)
    );
}
