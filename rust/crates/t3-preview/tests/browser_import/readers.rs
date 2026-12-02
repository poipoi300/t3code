//! Decrypting and mapping cookies from the two database formats.
use crate::support::*;
use t3_preview::browser_import::{
    cookies::{ReadFailure, SameSite, read_chromium, read_firefox},
    decrypt::{KeyFailure, KeyMaterial, decrypt_value},
};

fn keys() -> KeyMaterial {
    KeyMaterial::linux(Ok(Some("keyring-secret".into())))
}

#[test]
fn v10_and_v11_values_decrypt_with_the_fallback_and_keyring_keys() {
    let k = keys();
    let v10 = encrypt_value("v10", "peanuts", "a.com", "one", false);
    let v11 = encrypt_value("v11", "keyring-secret", "a.com", "two", false);
    assert_eq!(decrypt_value(&v10, &k, "a.com", 20).as_deref(), Some("one"));
    assert_eq!(decrypt_value(&v11, &k, "a.com", 20).as_deref(), Some("two"));
}

#[test]
fn the_empty_passphrase_key_is_the_documented_fallback_for_both_versions() {
    let k = keys();
    assert_eq!(
        decrypt_value(
            &encrypt_value("v10", "", "a.com", "x", false),
            &k,
            "a.com",
            20
        )
        .as_deref(),
        Some("x")
    );
    assert_eq!(
        decrypt_value(
            &encrypt_value("v11", "", "a.com", "y", false),
            &k,
            "a.com",
            20
        )
        .as_deref(),
        Some("y")
    );
}

#[test]
fn a_wrong_key_or_missing_keyring_secret_is_undecryptable_not_garbage() {
    let v11 = encrypt_value("v11", "someone-elses", "a.com", "two", false);
    assert_eq!(decrypt_value(&v11, &keys(), "a.com", 20), None);
    let no_ring = KeyMaterial::linux(Ok(None));
    let v11_ok = encrypt_value("v11", "keyring-secret", "a.com", "two", false);
    assert_eq!(decrypt_value(&v11_ok, &no_ring, "a.com", 20), None);
    assert_eq!(decrypt_value(b"v10short", &keys(), "a.com", 20), None);
    assert_eq!(decrypt_value(b"v1", &keys(), "a.com", 20), None);
}

#[test]
fn schema_24_values_must_carry_their_own_host_hash() {
    let k = keys();
    let bound = encrypt_value("v10", "peanuts", "a.com", "bound", true);
    assert_eq!(
        decrypt_value(&bound, &k, "a.com", 24).as_deref(),
        Some("bound")
    );
    // Moved to another host's row: the binding no longer matches, so it is refused.
    assert_eq!(decrypt_value(&bound, &k, "b.com", 24), None);
    // Without the binding, a schema-24 value is not accepted either.
    let unbound = encrypt_value("v10", "peanuts", "a.com", "unbound", false);
    assert_eq!(decrypt_value(&unbound, &k, "a.com", 24), None);
    assert_eq!(
        decrypt_value(&unbound, &k, "a.com", 23).as_deref(),
        Some("unbound")
    );
}

fn read(
    rows: &[ChromiumRow],
    version: i64,
    keys: &KeyMaterial,
) -> Result<t3_preview::browser_import::cookies::CookieRead, ReadFailure> {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("Cookies");
    create_chromium_database(&path, version, rows);
    read_chromium(&path, keys)
}

#[test]
fn chromium_rows_map_to_scoped_cookies() {
    let mut row = ChromiumRow::encrypted(
        "example.com",
        "sid",
        encrypt_value("v10", "peanuts", "example.com", "secret-value", true),
    );
    row.secure = true;
    row.http_only = true;
    row.same_site = 2;
    row.path = "/app";
    row.expires_utc = (1_900_000_000 + 11_644_473_600) * 1_000_000;
    let mut domain = ChromiumRow::plain(".sub.example.com", "d", "plain");
    domain.same_site = 0;
    let mut v6 = ChromiumRow::plain("::1", "six", "v");
    v6.secure = true;
    let result = read(&[row, domain, v6], 24, &keys()).expect("read");
    let cookies = result.cookies;
    assert_eq!(cookies[0].url, "https://example.com/app");
    assert_eq!(
        cookies[0].domain, None,
        "host-only cookies leave the domain out"
    );
    assert_eq!(cookies[0].value.expose(), "secret-value");
    assert!(cookies[0].secure && cookies[0].http_only);
    assert_eq!(cookies[0].same_site, SameSite::Strict);
    assert_eq!(cookies[0].expiration_date, Some(1_900_000_000));
    assert_eq!(cookies[1].url, "http://sub.example.com/");
    assert_eq!(cookies[1].domain.as_deref(), Some(".sub.example.com"));
    assert_eq!(cookies[1].same_site, SameSite::NoRestriction);
    assert_eq!(cookies[1].expiration_date, None, "session cookie");
    assert_eq!(cookies[2].url, "https://[::1]/");
}

#[test]
fn unspecified_same_site_is_not_widened_to_none() {
    let mut row = ChromiumRow::plain("a.com", "k", "v");
    row.same_site = -1;
    assert_eq!(
        read(&[row], 24, &keys()).expect("read").cookies[0].same_site,
        SameSite::Unspecified
    );
}

#[test]
fn partitioned_and_undecryptable_cookies_are_counted_by_host_not_imported() {
    let mut partitioned = ChromiumRow::plain(".p.com", "part", "v");
    partitioned.partition = "https://top.example";
    let broken = ChromiumRow::encrypted(
        "b.com",
        "broken",
        encrypt_value("v11", "wrong", "b.com", "x", true),
    );
    let fine = ChromiumRow::plain("ok.com", "ok", "v");
    let result = read(&[partitioned, broken, fine], 24, &keys()).expect("read");
    assert_eq!(result.cookies.len(), 1);
    assert_eq!(result.undecryptable, 2);
    assert_eq!(result.undecryptable_hosts, vec!["p.com", "b.com"]);
}

#[test]
fn schemas_before_15_have_no_partition_column() {
    let rows = [ChromiumRow::plain("a.com", "k", "v")];
    assert_eq!(read(&rows, 12, &keys()).expect("read").cookies.len(), 1);
}

#[test]
fn a_keyring_failure_surfaces_only_when_it_is_why_nothing_could_be_read() {
    let failing = KeyMaterial::linux(Err(KeyFailure::KeychainItemMissing));
    let v11 = ChromiumRow::encrypted(
        "a.com",
        "k",
        encrypt_value("v11", "ring", "a.com", "x", true),
    );
    assert_eq!(
        read(std::slice::from_ref(&v11), 24, &failing).err(),
        Some(ReadFailure::Key(KeyFailure::KeychainItemMissing))
    );
    // v10 still imports with a broken keyring, and then there is nothing to complain about.
    let v10 = ChromiumRow::encrypted(
        "a.com",
        "j",
        encrypt_value("v10", "peanuts", "a.com", "x", true),
    );
    let result = read(&[v10, v11], 24, &failing).expect("v10 imports");
    assert_eq!(result.cookies.len(), 1);
    assert_eq!(result.undecryptable, 1);
}

#[test]
fn a_database_that_is_not_sqlite_or_lacks_the_tables_is_read_failed() {
    let dir = tempfile::tempdir().expect("dir");
    let garbage = dir.path().join("garbage");
    std::fs::write(
        &garbage,
        b"this is not a database at all, just text".repeat(100),
    )
    .expect("write");
    assert_eq!(
        read_chromium(&garbage, &keys()).err(),
        Some(ReadFailure::ReadFailed)
    );
    assert_eq!(read_firefox(&garbage).err(), Some(ReadFailure::ReadFailed));

    let empty = dir.path().join("empty.db");
    rusqlite::Connection::open(&empty)
        .expect("db")
        .execute_batch("create table other(x)")
        .expect("schema");
    assert_eq!(
        read_chromium(&empty, &keys()).err(),
        Some(ReadFailure::ReadFailed)
    );
    assert_eq!(read_firefox(&empty).err(), Some(ReadFailure::ReadFailed));

    let truncated = dir.path().join("truncated.db");
    create_chromium_database(&truncated, 24, &[ChromiumRow::plain("a.com", "k", "v")]);
    let bytes = std::fs::read(&truncated).expect("read");
    std::fs::write(&truncated, &bytes[..bytes.len() / 2]).expect("truncate");
    assert!(read_chromium(&truncated, &keys()).is_err());
    assert_eq!(
        read_chromium(&dir.path().join("missing"), &keys()).err(),
        Some(ReadFailure::ReadFailed)
    );
}

#[test]
fn a_view_named_cookies_is_not_a_cookie_table() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("Cookies");
    let connection = rusqlite::Connection::open(&path).expect("db");
    // A view with every column the reader asks for would otherwise read like the real table.
    connection
        .execute_batch(
            "create table meta(key text unique not null, value text); insert into meta values('version','24');
             create view cookies as select 'a.com' as host_key, 'n' as name, 'v' as value, x'' as encrypted_value,
               '/' as path, 0 as expires_utc, 0 as is_secure, 0 as is_httponly, -1 as samesite, '' as top_frame_site_key;",
        )
        .expect("schema");
    drop(connection);
    assert_eq!(
        read_chromium(&path, &keys()).err(),
        Some(ReadFailure::ReadFailed)
    );
}

#[test]
fn a_hostile_meta_version_is_read_failed() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("Cookies");
    create_chromium_database(&path, 24, &[]);
    rusqlite::Connection::open(&path)
        .expect("db")
        .execute(
            "update meta set value = 'not a number' where key = 'version'",
            [],
        )
        .expect("update");
    assert_eq!(
        read_chromium(&path, &keys()).err(),
        Some(ReadFailure::ReadFailed)
    );
}

#[test]
fn writes_the_browser_had_not_checkpointed_are_read_and_the_source_is_untouched() {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("Cookies");
    create_chromium_database(&path, 24, &[ChromiumRow::plain("a.com", "old", "v")]);
    let live = rusqlite::Connection::open(&path).expect("db");
    live.pragma_update(None, "journal_mode", "wal")
        .expect("wal");
    live.pragma_update(None, "wal_autocheckpoint", 0)
        .expect("no checkpoint");
    live.execute(
        "insert into cookies(creation_utc, host_key, top_frame_site_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite) values(1,'a.com','','new','v',x'','/',0,0,0,-1)",
        [],
    )
    .expect("insert");
    assert!(dir.path().join("Cookies-wal").exists());
    let before = snapshot_tree(dir.path());
    let result = read_chromium(&path, &keys()).expect("read");
    let mut names: Vec<_> = result.cookies.iter().map(|c| c.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["new", "old"]);
    assert_eq!(
        snapshot_tree(dir.path()),
        before,
        "source files are byte-identical afterwards"
    );
    drop(live);
}

#[test]
fn the_private_copy_is_owner_only_and_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;
    use t3_preview::browser_import::cookies::Snapshot;
    let scratch = tempfile::tempdir().expect("scratch");
    let path = scratch.path().join("Cookies");
    create_chromium_database(&path, 24, &[ChromiumRow::plain("a.com", "k", "v")]);
    let snapshot = Snapshot::copy(&path).expect("copy");
    let copy = snapshot.path().to_path_buf();
    assert!(copy.exists());
    assert_ne!(copy, path);
    assert_eq!(
        std::fs::metadata(&copy).expect("meta").permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(copy.parent().expect("dir"))
            .expect("meta")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "the directory is private too"
    );
    drop(snapshot);
    assert!(!copy.exists());
}

fn firefox(
    rows: &[FirefoxRow],
    version: i64,
) -> Vec<t3_preview::browser_import::cookies::ImportedCookie> {
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("cookies.sqlite");
    create_firefox_database(&path, version, rows);
    read_firefox(&path).expect("read").cookies
}

#[test]
fn firefox_expiry_is_milliseconds_from_schema_16_and_seconds_before() {
    let mut row = FirefoxRow::new("a.com", "k", "v");
    row.expiry = 1_900_000_000_000;
    assert_eq!(firefox(&[row], 16)[0].expiration_date, Some(1_900_000_000));
    let mut old = FirefoxRow::new("a.com", "k", "v");
    old.expiry = 1_900_000_000;
    assert_eq!(firefox(&[old], 12)[0].expiration_date, Some(1_900_000_000));
    assert_eq!(
        firefox(&[FirefoxRow::new("a.com", "k", "v")], 16)[0].expiration_date,
        None
    );
}

#[test]
fn firefox_same_site_uses_the_raw_value_only_for_schemas_10_to_14() {
    let mut defaulted = FirefoxRow::new("a.com", "k", "v");
    defaulted.same_site = Some(1);
    defaulted.raw_same_site = 0;
    assert_eq!(
        firefox(&[defaulted], 12)[0].same_site,
        SameSite::Unspecified
    );
    let mut explicit_lax = FirefoxRow::new("a.com", "k", "v");
    explicit_lax.same_site = Some(1);
    explicit_lax.raw_same_site = 1;
    assert_eq!(firefox(&[explicit_lax], 12)[0].same_site, SameSite::Lax);
    let mut lax_now = FirefoxRow::new("a.com", "k", "v");
    lax_now.same_site = Some(1);
    lax_now.raw_same_site = 0;
    assert_eq!(
        firefox(&[lax_now], 16)[0].same_site,
        SameSite::Lax,
        "schema 16 has no raw column"
    );
    let mut null_value = FirefoxRow::new("a.com", "k", "v");
    null_value.same_site = None;
    assert_eq!(
        firefox(&[null_value], 16)[0].same_site,
        SameSite::Unspecified
    );
    let mut strict = FirefoxRow::new("a.com", "k", "v");
    strict.same_site = Some(2);
    assert_eq!(firefox(&[strict], 16)[0].same_site, SameSite::Strict);
}

#[test]
fn firefox_reads_default_container_cookies_only() {
    let mut container = FirefoxRow::new("a.com", "c", "v");
    container.origin_attributes = "^userContextId=1";
    let mut private = FirefoxRow::new("a.com", "p", "v");
    private.origin_attributes = "^privateBrowsingId=1";
    let cookies = firefox(
        &[FirefoxRow::new("a.com", "ok", "v"), container, private],
        16,
    );
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name, "ok");
}

#[test]
fn imported_cookie_debug_and_secret_hide_the_value() {
    let cookie = read(
        &[ChromiumRow::plain("a.com", "k", "super-secret-value")],
        24,
        &keys(),
    )
    .expect("read")
    .cookies
    .remove(0);
    let debug = format!("{cookie:?} {:?}", cookie.value);
    assert!(!debug.contains("super-secret-value"), "{debug}");
    assert!(debug.contains("redacted"));
}
