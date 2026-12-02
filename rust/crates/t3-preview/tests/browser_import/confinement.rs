//! Symlinks, `..` and size limits: nothing outside the known roots is read.
use crate::support::*;
use std::os::unix::fs::symlink;
use t3_contracts::base_schemas::TrimmedNonEmptyString as Text;
use t3_contracts::browser_import::{BrowserImportInput, BrowserImportSourceId as Id};
use t3_preview::browser_import::{
    confine::{Refusal, Root, copy_bounded, read_bounded},
    discovery::{list_source_profiles, open_roots, resolve_cookie_database},
    sources::definition,
};

fn input(id: Id, directory: &str) -> BrowserImportInput {
    BrowserImportInput {
        source_id: id,
        source_profile_directory: Text(directory.into()),
        target_profile_id: "profile-x".to_owned(),
    }
}

fn listed(home: &Home, id: Id) -> Vec<String> {
    list_source_profiles(definition(id).expect("source"), &home.context())
        .into_iter()
        .map(|profile| profile.directory.0)
        .collect()
}

#[test]
fn a_symlinked_profile_directory_pointing_outside_the_root_is_not_listed_or_read() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    simple_chromium_database(&home.outside().join("Network/Cookies"), 9);
    symlink(home.outside(), root.join("Profile 7")).expect("link");
    write(
        &root.join("Local State"),
        r#"{"profile":{"info_cache":{"Default":{"name":"One"},"Profile 7":{"name":"Linked"}}}}"#,
    );
    assert_eq!(listed(&home, Id::Chrome), vec!["Default"]);
}

#[test]
fn a_symlinked_network_directory_or_cookie_file_is_not_followed() {
    let home = Home::new();
    let root = home.config().join("google-chrome");
    simple_chromium_database(&home.outside().join("Cookies"), 9);
    mkdir(&root.join("Default"));
    symlink(home.outside(), root.join("Default/Network")).expect("link");
    assert!(
        listed(&home, Id::Chrome).is_empty(),
        "symlinked Network directory"
    );

    let home = Home::new();
    let root = home.config().join("google-chrome");
    simple_chromium_database(&home.outside().join("real-cookies"), 9);
    mkdir(&root.join("Default/Network"));
    symlink(
        home.outside().join("real-cookies"),
        root.join("Default/Network/Cookies"),
    )
    .expect("link");
    assert!(
        listed(&home, Id::Chrome).is_empty(),
        "symlinked Cookies file"
    );
}

#[test]
fn a_symlinked_local_state_is_not_read() {
    let home = Home::new();
    let root = home.config().join("google-chrome");
    write(
        &home.outside().join("state.json"),
        r#"{"profile":{"info_cache":{"Planted":{"name":"Planted"}}}}"#,
    );
    simple_chromium_database(&root.join("Planted/Network/Cookies"), 1);
    symlink(home.outside().join("state.json"), root.join("Local State")).expect("link");
    // Local State is ignored, so the directory scan finds the profile under its own name only.
    assert_eq!(listed(&home, Id::Chrome), vec!["Planted"]);
    let profiles = list_source_profiles(definition(Id::Chrome).expect("source"), &home.context());
    assert_eq!(profiles[0].name.0, "Planted");
}

#[test]
fn a_symlinked_root_the_user_chose_is_resolved_once_and_still_confined() {
    let home = Home::new();
    let real = home.outside().join("moved-chrome");
    simple_chromium_database(&real.join("Default/Network/Cookies"), 2);
    mkdir(&home.config());
    symlink(&real, home.config().join("google-chrome")).expect("link");
    assert_eq!(listed(&home, Id::Chrome), vec!["Default"]);
    // A link inside the moved root still does not lead out of it.
    symlink(home.outside(), real.join("Profile 3")).expect("link");
    assert_eq!(listed(&home, Id::Chrome), vec!["Default"]);
}

#[test]
fn root_refuses_dot_dot_absolute_and_symlink_components() {
    let home = Home::new();
    let root_path = home.path().join("root");
    mkdir(&root_path.join("a/b"));
    write(&root_path.join("a/b/file"), "x");
    symlink(home.outside(), root_path.join("link")).expect("link");
    let root = Root::open(&root_path, true).expect("root");
    assert!(root.file(std::path::Path::new("a/b/file")).is_ok());
    assert_eq!(
        root.file(std::path::Path::new("../outside/x")),
        Err(Refusal::Escapes)
    );
    assert_eq!(
        root.file(std::path::Path::new("a/../../x")),
        Err(Refusal::Escapes)
    );
    assert_eq!(
        root.file(std::path::Path::new("/etc/passwd")),
        Err(Refusal::Escapes)
    );
    assert_eq!(
        root.dir(std::path::Path::new("link")),
        Err(Refusal::Escapes)
    );
    assert_eq!(
        root.file(std::path::Path::new("link/anything")),
        Err(Refusal::Escapes)
    );
    assert_eq!(
        root.file(std::path::Path::new("a/missing")),
        Err(Refusal::Missing)
    );
    assert_eq!(
        root.file(std::path::Path::new("a/b")),
        Err(Refusal::Missing),
        "a directory is not a file"
    );
}

#[test]
fn a_database_that_is_replaced_by_a_symlink_after_listing_is_refused_at_open() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let roots = open_roots(definition(Id::Chrome).expect("source"), &home.context());
    let database =
        resolve_cookie_database(definition(Id::Chrome).expect("source"), &roots, "Default")
            .expect("resolve")
            .expect("database");
    simple_chromium_database(&home.outside().join("evil"), 9);
    std::fs::remove_file(&database).expect("remove");
    symlink(home.outside().join("evil"), &database).expect("swap");
    assert_eq!(read_bounded(&database, 1 << 20), Err(Refusal::Escapes));
    let _ = root;
}

#[test]
fn oversized_files_are_refused_before_and_while_reading() {
    let home = Home::new();
    let path = home.outside().join("big");
    std::fs::write(&path, vec![0u8; 4096]).expect("write");
    assert_eq!(read_bounded(&path, 1024), Err(Refusal::TooLarge));
    assert_eq!(read_bounded(&path, 4096).map(|bytes| bytes.len()), Ok(4096));
    assert_eq!(
        copy_bounded(&path, &home.outside().join("copy"), 1024),
        Err(Refusal::TooLarge)
    );
}

#[test]
fn a_sparse_database_over_the_limit_makes_the_import_unreadable_without_reading_it() {
    use t3_preview::browser_import::cookies::MAX_DATABASE_BYTES;
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let database = root.join("Default/Network/Cookies");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&database)
        .expect("open")
        .set_len(MAX_DATABASE_BYTES + 1)
        .expect("grow");
    let sink = FakeSink::default();
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt")
        .block_on(importer(&home, &sink, &FakeKeyring::none()).import(
            &input(Id::Chrome, "Default"),
            t3_preview::browser_import::importer::Target::New("profile-new"),
        ));
    assert_eq!(
        outcome.expect_err("oversized").reason(),
        t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed
    );
    assert!(sink.written().is_empty());
}

#[test]
fn an_unreadable_database_is_read_failed_not_a_panic() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let database = root.join("Default/Network/Cookies");
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o000)).expect("chmod");
    let sink = FakeSink::default();
    let outcome = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt")
        .block_on(importer(&home, &sink, &FakeKeyring::none()).import(
            &input(Id::Chrome, "Default"),
            t3_preview::browser_import::importer::Target::New("profile-new"),
        ));
    std::fs::set_permissions(&database, std::fs::Permissions::from_mode(0o600)).expect("restore");
    assert_eq!(
        outcome.expect_err("unreadable").reason(),
        t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed
    );
}

#[test]
fn a_requested_profile_directory_that_is_not_in_the_listing_is_unknown_even_if_it_exists() {
    let home = Home::new();
    chrome_tree(&home, &[("Default", "One", 1)]);
    simple_chromium_database(&home.outside().join("Network/Cookies"), 9);
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("rt");
    let sink = FakeSink::default();
    let keyring = FakeKeyring::none();
    for hostile in [
        "../../outside".to_owned(),
        home.outside().to_string_lossy().into_owned(),
        "Default/../Default".to_owned(),
        "Default/".to_owned(),
    ] {
        let outcome = rt.block_on(importer(&home, &sink, &keyring).import(
            &input(Id::Chrome, &hostile),
            t3_preview::browser_import::importer::Target::New("profile-new"),
        ));
        assert_eq!(
            outcome.expect_err("unknown").reason(),
            t3_contracts::browser_import::BrowserImportFailureReason::UnknownSourceProfile,
            "{hostile}"
        );
    }
    assert!(sink.written().is_empty());
    assert!(
        keyring.calls().is_empty(),
        "no secret was requested for an unlisted profile"
    );
}

#[test]
fn an_oversized_file_is_refused_at_open_before_any_byte_is_read() {
    // The bounded read would also stop it; this checks the descriptor's size alone refuses it.
    let dir = tempfile::tempdir().expect("dir");
    let path = dir.path().join("Cookies");
    std::fs::write(&path, [0_u8; 11]).expect("write");
    assert_eq!(
        t3_preview::browser_import::confine::open_regular(&path, 10).map(|_| ()),
        Err(t3_preview::browser_import::confine::Refusal::TooLarge)
    );
    assert!(t3_preview::browser_import::confine::open_regular(&path, 11).is_ok());
}
