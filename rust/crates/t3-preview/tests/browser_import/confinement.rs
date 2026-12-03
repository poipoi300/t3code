//! Symlinks, `..` and size limits: nothing outside the known roots is read.
use crate::support::*;
use std::os::unix::fs::symlink;
use t3_contracts::base_schemas::TrimmedNonEmptyString as Text;
use t3_contracts::browser_import::{BrowserImportInput, BrowserImportSourceId as Id};
use t3_preview::browser_import::{
    confine::{Refusal, Root, copy_bounded, copy_together, read_bounded},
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
            .expect("database")
            .path()
            .to_path_buf();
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

fn import_now(
    importer: &t3_preview::browser_import::importer::BrowserImporter,
    directory: &str,
) -> Result<
    t3_contracts::browser_import::BrowserImportResult,
    t3_preview::browser_import::importer::ImportError,
> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt")
        .block_on(importer.import(
            &input(Id::Chrome, directory),
            t3_preview::browser_import::importer::Target::New("profile-new"),
        ))
}

#[test]
fn a_database_hard_linked_to_a_file_outside_the_root_is_refused() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let outside = home.outside().join("Cookies");
    simple_chromium_database(&outside, 9);
    let database = root.join("Default/Network/Cookies");
    std::fs::remove_file(&database).expect("remove");
    std::fs::hard_link(&outside, &database).expect("hard link");
    let sink = FakeSink::default();
    let outcome = import_now(&importer(&home, &sink, &FakeKeyring::none()), "Default");
    assert_eq!(
        outcome.expect_err("a hard link is refused").reason(),
        t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed
    );
    assert!(sink.written().is_empty());
}

#[test]
fn a_write_ahead_log_hard_linked_elsewhere_is_refused() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let outside = home.outside().join("secret");
    std::fs::write(&outside, b"not yours").expect("outside");
    std::fs::hard_link(&outside, root.join("Default/Network/Cookies-wal")).expect("hard link");
    let sink = FakeSink::default();
    let outcome = import_now(&importer(&home, &sink, &FakeKeyring::none()), "Default");
    assert_eq!(
        outcome.expect_err("a hard-linked log is refused").reason(),
        t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed
    );
}

/// The log is opened in the database's own held directory, with the same refusals: a symlink in
/// its place is not followed to a file outside the root.
#[test]
fn a_write_ahead_log_that_is_a_symlink_is_not_followed() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let outside = home.outside().join("secret");
    std::fs::write(&outside, b"not yours").expect("outside");
    std::os::unix::fs::symlink(&outside, root.join("Default/Network/Cookies-wal"))
        .expect("symlink");
    let sink = FakeSink::default();
    let outcome = import_now(&importer(&home, &sink, &FakeKeyring::none()), "Default");
    assert_eq!(
        outcome.expect_err("a symlinked log is refused").reason(),
        t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed
    );
    assert!(sink.written().is_empty());
}

#[test]
fn swapping_a_directory_for_a_symlink_while_the_keyring_answers_cannot_redirect_the_read() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    let evil = home.outside().join("evil-network");
    simple_chromium_database(&evil.join("Cookies"), 9);
    let network = root.join("Default/Network");
    let swap = {
        let network = network.clone();
        let evil = evil.clone();
        move || {
            std::fs::rename(&network, network.with_file_name("Network.moved")).expect("move");
            symlink(&evil, &network).expect("link");
        }
    };
    let sink = FakeSink::default();
    let importer = importer_with(
        &home,
        std::sync::Arc::new(sink.clone()),
        std::sync::Arc::new(HookKeyring(Box::new(swap))),
    );
    let outcome = import_now(&importer, "Default");
    assert!(
        std::fs::symlink_metadata(&network)
            .expect("swapped")
            .file_type()
            .is_symlink(),
        "the swap happened during the import"
    );
    // The import reads the directory it resolved (now moved aside), never the one swapped in.
    let written = sink.written().len();
    assert!(
        outcome.is_err() || written == 1,
        "read through the swapped-in symlink: {outcome:?}, {written} written"
    );
    assert_ne!(written, 9);
}

#[test]
fn a_browser_root_that_is_itself_a_symlink_is_not_opened() {
    let home = Home::new();
    let elsewhere = home.outside().join("chrome-elsewhere");
    simple_chromium_database(&elsewhere.join("Default/Network/Cookies"), 1);
    write(
        &elsewhere.join("Local State"),
        r#"{"profile":{"info_cache":{"Default":{"name":"One"}}}}"#,
    );
    mkdir(&home.config());
    symlink(&elsewhere, home.config().join("google-chrome")).expect("link root");
    assert!(Root::open(&home.config().join("google-chrome"), true).is_none());
    assert!(listed(&home, Id::Chrome).is_empty());
}

/// A database and its log can both hold more than they measured (the browser kept writing
/// after the size check): the shared limit is spent as bytes are copied, so together they
/// still stop at it. `/proc/self/cmdline` is such a file every time: regular, size 0 when
/// measured, and longer when read.
#[test]
fn files_longer_than_they_measured_still_share_one_limit() {
    let length = std::fs::read("/proc/self/cmdline").expect("cmdline").len() as u64;
    assert!(length > 0);
    let dir = tempfile::tempdir().expect("dir");
    let open = || std::fs::File::open("/proc/self/cmdline").expect("open");
    // Each copy fits alone; the two together do not.
    let limit = length + length / 2;
    let files = vec![
        (open(), dir.path().join("Cookies")),
        (open(), dir.path().join("Cookies-wal")),
    ];
    assert_eq!(copy_together(files, limit), Err(Refusal::TooLarge));
    // Within the limit together, both are copied whole.
    let files = vec![
        (open(), dir.path().join("a")),
        (open(), dir.path().join("b")),
    ];
    assert_eq!(copy_together(files, 2 * length), Ok(()));
    for name in ["a", "b"] {
        assert_eq!(
            std::fs::metadata(dir.path().join(name))
                .expect("copy")
                .len(),
            length
        );
    }
}

/// A FIFO where a file is expected must not hang the import: nothing will ever write to it.
/// Listing already refuses a database that is not a regular file, so these are the two opens
/// one can reach: the `-wal` log beside the database, and the database swapped for a FIFO
/// after it was listed (while the keyring answers).
#[test]
fn a_fifo_in_place_of_the_log_or_the_database_does_not_hang_the_import() {
    use nix::{sys::stat::Mode, unistd::mkfifo};
    fn within_seconds<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = send.send(work());
        });
        receive
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the import hung opening a FIFO")
    }
    let fifo = |path: &std::path::Path| mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).expect("fifo");

    // A FIFO log is no log: the database alone is read.
    let written = within_seconds(move || {
        let home = Home::new();
        let root = chrome_tree(&home, &[("Default", "One", 1)]);
        fifo(&root.join("Default/Network/Cookies-wal"));
        let sink = FakeSink::default();
        let outcome = import_now(&importer(&home, &sink, &FakeKeyring::none()), "Default");
        outcome
            .map(|result| result.imported)
            .map_err(|error| error.reason())
    });
    assert_eq!(written, Ok(1));

    // The database swapped for a FIFO after it was listed is refused.
    let outcome = within_seconds(move || {
        let home = Home::new();
        let root = chrome_tree(&home, &[("Default", "One", 1)]);
        let database = root.join("Default/Network/Cookies");
        let swap = move || {
            std::fs::remove_file(&database).expect("remove");
            mkfifo(&database, Mode::S_IRUSR | Mode::S_IWUSR).expect("fifo");
        };
        let sink = FakeSink::default();
        let importer = importer_with(
            &home,
            std::sync::Arc::new(sink.clone()),
            std::sync::Arc::new(HookKeyring(Box::new(swap))),
        );
        let outcome = import_now(&importer, "Default");
        (
            outcome
                .map(|result| result.imported)
                .map_err(|error| error.reason()),
            sink.written().len(),
        )
    });
    assert_eq!(
        outcome,
        (
            Err(t3_contracts::browser_import::BrowserImportFailureReason::ReadFailed),
            0
        )
    );
}
