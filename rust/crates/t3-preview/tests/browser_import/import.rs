//! The import: policy, source and destination checks, single flight and the result.
use crate::support::*;
use std::sync::Arc;
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString as Text,
    browser_import::{
        BrowserImportFailureReason as Reason, BrowserImportInput, BrowserImportSourceId as Id,
    },
};
use t3_preview::browser_import::{
    decrypt::KeyFailure,
    importer::{AllowAll, BrowserImporter, ImportError, MAX_SKIPPED_DOMAINS, Target, reason_name},
};

fn input(id: Id, directory: &str) -> BrowserImportInput {
    BrowserImportInput {
        source_id: id,
        source_profile_directory: Text(directory.into()),
        target_profile_id: "ignored-by-importer".into(),
    }
}

fn chrome(home: &Home, rows: &[ChromiumRow]) {
    let root = chrome_tree(home, &[("Default", "One", 0)]);
    create_chromium_database(&root.join("Default/Network/Cookies"), 24, rows);
}

#[tokio::test]
async fn imports_into_a_new_profile_and_flushes_once() {
    let home = Home::new();
    chrome(
        &home,
        &[
            ChromiumRow::plain("a.com", "one", "1"),
            ChromiumRow::encrypted(
                "b.com",
                "two",
                encrypt_value("v10", "peanuts", "b.com", "2", true),
            ),
        ],
    );
    let sink = FakeSink::default();
    let keyring = FakeKeyring::none();
    let result = importer(&home, &sink, &keyring)
        .import(&input(Id::Chrome, "Default"), Target::New("profile-new"))
        .await
        .expect("import");
    assert_eq!((result.imported, result.skipped), (2, 0));
    assert!(result.skipped_domains.is_empty());
    let written = sink.written();
    assert_eq!(written.len(), 2);
    assert!(written.iter().all(|(profile, _)| profile == "profile-new"));
    assert_eq!(sink.log.lock().unwrap().flushed, vec!["profile-new"]);
    assert_eq!(
        keyring.calls(),
        vec!["chrome"],
        "the Chrome keyring entry, once"
    );
    // A settled import keeps its new profile: neither given back nor released by the drop guard.
    let log = sink.log.lock().unwrap();
    assert!(log.abandoned.is_empty() && log.released.is_empty());
}

#[tokio::test]
async fn nothing_imported_means_nothing_flushed() {
    let home = Home::new();
    chrome(&home, &[]);
    let sink = FakeSink::default();
    let result = importer(&home, &sink, &FakeKeyring::none())
        .import(&input(Id::Chrome, "Default"), Target::New("profile-new"))
        .await
        .expect("import");
    assert_eq!((result.imported, result.skipped), (0, 0));
    assert!(sink.log.lock().unwrap().flushed.is_empty());
}

#[tokio::test]
async fn a_destination_that_already_exists_is_refused_before_any_secret_is_read() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let sink = FakeSink::with_existing(&["profile-taken"]);
    let keyring = FakeKeyring::none();
    let error = importer(&home, &sink, &keyring)
        .import(&input(Id::Chrome, "Default"), Target::New("profile-taken"))
        .await
        .expect_err("collision");
    assert_eq!(error.reason(), Reason::SessionUnavailable);
    assert!(sink.written().is_empty());
    assert!(keyring.calls().is_empty());
}

#[tokio::test]
async fn an_existing_target_may_be_merged_into() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let sink = FakeSink::with_existing(&["work"]);
    let importer = importer(&home, &sink, &FakeKeyring::none());
    // Whether a saved profile still exists is the client's check against its settings
    // (`preview/settings/import.rs`); the host takes any profile that is not new.
    let merged = importer
        .import(&input(Id::Chrome, "Default"), Target::Existing("work"))
        .await
        .expect("merge");
    assert_eq!(merged.imported, 1);
    assert_eq!(sink.written()[0].0, "work");
}

#[tokio::test]
async fn incognito_and_malformed_destinations_are_never_written() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let sink = FakeSink::with_existing(&["incognito", " padded"]);
    let importer = importer(&home, &sink, &FakeKeyring::none());
    for target in [
        Target::Existing("incognito"),
        Target::New("incognito"),
        Target::Existing(" padded"),
        Target::New(""),
    ] {
        let error = importer
            .import(&input(Id::Chrome, "Default"), target)
            .await
            .expect_err("refused");
        assert_eq!(error.reason(), Reason::SessionUnavailable, "{target:?}");
    }
    assert!(sink.written().is_empty());
}

#[tokio::test]
async fn a_second_import_while_one_runs_is_refused_and_the_first_still_completes() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let sink = FakeSink {
        gate: Some(gate.clone()),
        entered: Some(entered.clone()),
        ..FakeSink::default()
    };
    let importer = Arc::new(importer(&home, &sink, &FakeKeyring::none()));
    let first = {
        let importer = importer.clone();
        tokio::spawn(async move {
            importer
                .import(&input(Id::Chrome, "Default"), Target::New("profile-a"))
                .await
        })
    };
    entered.notified().await;
    let second = importer
        .import(&input(Id::Chrome, "Default"), Target::New("profile-b"))
        .await
        .expect_err("busy");
    assert_eq!(second.reason(), Reason::ReadFailed);
    gate.notify_one();
    let first = first.await.expect("join").expect("first import");
    assert_eq!(first.imported, 1);
    // The slot is free again afterwards.
    let third = importer
        .import(&input(Id::Chrome, "Default"), Target::New("profile-c"))
        .await
        .expect("third import");
    assert_eq!(third.imported, 1);
    let profiles: Vec<_> = sink
        .written()
        .into_iter()
        .map(|(profile, _)| profile)
        .collect();
    assert_eq!(
        profiles,
        vec!["profile-a", "profile-c"],
        "the refused import wrote nothing"
    );
}

#[tokio::test]
async fn an_import_dropped_midway_releases_the_slot() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let gate = Arc::new(tokio::sync::Notify::new());
    let entered = Arc::new(tokio::sync::Notify::new());
    let sink = FakeSink {
        gate: Some(gate.clone()),
        entered: Some(entered.clone()),
        ..FakeSink::default()
    };
    let importer = importer(&home, &sink, &FakeKeyring::none());
    {
        let request = input(Id::Chrome, "Default");
        let pending = importer.import(&request, Target::New("profile-a"));
        tokio::pin!(pending);
        tokio::select! {
            _ = &mut pending => panic!("gated import must not finish"),
            () = entered.notified() => {}
        }
    }
    gate.notify_one();
    let again = importer
        .import(&input(Id::Chrome, "Default"), Target::New("profile-b"))
        .await
        .expect("slot freed");
    assert_eq!(again.imported, 1);
}

#[tokio::test]
async fn the_managed_policy_stops_the_import_before_any_read() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let sink = FakeSink::default();
    let keyring = FakeKeyring::none();
    let blocked = BrowserImporter::new(
        home.context(),
        Arc::new(sink.clone()),
        Arc::new(keyring.clone()),
        Arc::new(Deny(
            "Acme's policy does not allow importing browser cookies.",
        )),
    );
    let error = blocked
        .import(&input(Id::Chrome, "Default"), Target::New("p"))
        .await
        .expect_err("denied");
    assert_eq!(
        error,
        ImportError::Policy("Acme's policy does not allow importing browser cookies.".into())
    );
    assert!(keyring.calls().is_empty());
    assert_eq!(sink.log.lock().unwrap().existence_checks, 0);
    assert!(sink.written().is_empty());
}

#[tokio::test]
async fn unavailable_sources_report_why() {
    let home = Home::new();
    let sink = FakeSink::default();
    let importer = importer(&home, &sink, &FakeKeyring::none());
    let cases = [
        (Id::Chrome, Reason::NotInstalled),
        (Id::Arc, Reason::UnsupportedPlatform),
        (Id::Safari, Reason::UnsupportedPlatform),
    ];
    for (id, reason) in cases {
        let error = importer
            .import(&input(id, "Default"), Target::New("p"))
            .await
            .expect_err("blocked");
        assert_eq!(error.reason(), reason);
    }
}

#[tokio::test]
async fn a_running_browser_blocks_the_import_and_nothing_is_read() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    std::os::unix::fs::symlink(
        format!(
            "{}-{}",
            t3_preview::browser_import::lock::hostname(),
            std::process::id()
        ),
        root.join("SingletonLock"),
    )
    .expect("lock");
    let sink = FakeSink::default();
    let keyring = FakeKeyring::none();
    let error = importer(&home, &sink, &keyring)
        .import(&input(Id::Chrome, "Default"), Target::New("p"))
        .await
        .expect_err("running");
    assert_eq!(error.reason(), Reason::BrowserRunning);
    assert!(keyring.calls().is_empty());
    assert!(sink.written().is_empty());
}

#[tokio::test]
async fn keyring_denial_stops_the_import_but_a_missing_keyring_does_not_block_v10() {
    let home = Home::new();
    chrome(
        &home,
        &[ChromiumRow::encrypted(
            "a.com",
            "one",
            encrypt_value("v10", "peanuts", "a.com", "1", true),
        )],
    );
    let sink = FakeSink::default();
    let denied = importer(
        &home,
        &sink,
        &FakeKeyring::answering(Err(KeyFailure::NeedsKeychainApproval)),
    )
    .import(&input(Id::Chrome, "Default"), Target::New("p"))
    .await
    .expect_err("consent");
    assert_eq!(denied.reason(), Reason::NeedsKeychainApproval);
    assert!(sink.written().is_empty());
    let unavailable = importer(
        &home,
        &sink,
        &FakeKeyring::answering(Err(KeyFailure::KeychainUnavailable)),
    )
    .import(&input(Id::Chrome, "Default"), Target::New("p"))
    .await
    .expect("v10 still imports");
    assert_eq!(unavailable.imported, 1);
}

#[tokio::test]
async fn firefox_needs_no_keyring() {
    let home = Home::new();
    firefox_tree(
        &home,
        &[("p.default", "p", vec![FirefoxRow::new(".a.com", "k", "v")])],
    );
    let keyring = FakeKeyring::none();
    let sink = FakeSink::default();
    let result = importer(&home, &sink, &keyring)
        .import(&input(Id::Firefox, "p.default"), Target::New("p"))
        .await
        .expect("import");
    assert_eq!(result.imported, 1);
    assert!(keyring.calls().is_empty());
}

#[tokio::test]
async fn rejected_and_implausible_cookies_are_skipped_and_their_domains_listed_capped_at_20() {
    let home = Home::new();
    let mut rows = vec![
        ChromiumRow::plain("ok.com", "ok", "v"),
        ChromiumRow::plain("bad.com", "reject-me", "v"),
    ];
    let hosts: Vec<&'static str> = (0..30)
        .map(|i| &*Box::leak(format!("h{i}.com").into_boxed_str()))
        .collect();
    for host in &hosts {
        rows.push(ChromiumRow::plain(host, "reject-me", "v"));
    }
    rows.push(ChromiumRow::plain("nul.com", "ctl\nname", "v"));
    rows.push(ChromiumRow::plain("crlf.com", "n", "line\r\nbreak"));
    chrome(&home, &rows);
    let sink = FakeSink::default();
    sink.log
        .lock()
        .unwrap()
        .reject_names
        .insert("reject-me".into());
    let result = importer(&home, &sink, &FakeKeyring::none())
        .import(&input(Id::Chrome, "Default"), Target::New("p"))
        .await
        .expect("import");
    assert_eq!(result.imported, 1);
    assert_eq!(result.skipped, 33);
    assert_eq!(result.skipped_domains.len(), MAX_SKIPPED_DOMAINS);
    assert_eq!(result.skipped_domains[0], "bad.com");
    assert_eq!(sink.written().len(), 1);
}

#[tokio::test]
async fn list_sources_reports_profiles_only_for_available_sources() {
    let home = Home::new();
    chrome_tree(&home, &[("Default", "One", 3)]);
    let sink = FakeSink::default();
    let sources = importer(&home, &sink, &FakeKeyring::none())
        .list_sources()
        .await;
    assert_eq!(sources.len(), 10);
    let chrome = sources.iter().find(|s| s.id == Id::Chrome).expect("chrome");
    assert_eq!(chrome.unavailable, None);
    assert_eq!(chrome.profiles[0].cookie_count, Some(Some(3)));
    let firefox = sources
        .iter()
        .find(|s| s.id == Id::Firefox)
        .expect("firefox");
    assert!(firefox.profiles.is_empty());
    assert!(firefox.unavailable.is_some());
}

#[tokio::test]
async fn errors_and_results_never_contain_a_cookie_value_or_a_path() {
    let home = Home::new();
    chrome(
        &home,
        &[
            ChromiumRow::plain("a.com", "name-secret", "value-secret"),
            ChromiumRow::encrypted(
                "a.com",
                "x",
                encrypt_value("v11", "wrong", "a.com", "enc-secret", true),
            ),
        ],
    );
    let sink = FakeSink::default();
    sink.log
        .lock()
        .unwrap()
        .reject_names
        .insert("name-secret".into());
    let result = importer(&home, &sink, &FakeKeyring::none())
        .import(&input(Id::Chrome, "Default"), Target::New("p"))
        .await
        .expect("import");
    let text = format!("{result:?}");
    for secret in ["value-secret", "enc-secret", "name-secret"] {
        assert!(!text.contains(secret), "{text}");
    }
    let error = importer(&home, &sink, &FakeKeyring::none())
        .import(&input(Id::Chrome, "../../etc"), Target::New("p"))
        .await
        .expect_err("unknown");
    let rendered = format!("{error} {error:?}");
    assert!(
        !rendered.contains(&home.dir.path().to_string_lossy().into_owned()),
        "{rendered}"
    );
    assert_eq!(
        error.to_string(),
        "Importing cookies from chrome failed: unknownSourceProfile."
    );
    assert_eq!(
        reason_name(Reason::ProfileLimitReached),
        "profileLimitReached"
    );
    let _ = AllowAll;
}

fn sink_without_browser(
    profiles: &std::path::Path,
) -> Arc<t3_preview::browser_import::profile_sink::ChromiumProfileSink> {
    Arc::new(
        t3_preview::browser_import::profile_sink::ChromiumProfileSink::new(
            "/nonexistent/chromium".into(),
            profiles.to_path_buf(),
        ),
    )
}

#[tokio::test]
async fn an_existing_profile_that_was_never_launched_is_a_valid_destination() {
    // `resolvePartitionScope` maps "default" (or any saved profile) to its partition whether or
    // not the browser ever ran it; the directory appears when it first does.
    // Nothing to write, so this sink (which has no browser) never starts one: the result shows
    // the destination itself was accepted.
    let home = Home::new();
    chrome(&home, &[]);
    let profiles = home.outside().join("profiles");
    let importer = importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(FakeKeyring::none()),
    );
    let result = importer
        .import(&input(Id::Chrome, "Default"), Target::Existing("default"))
        .await;
    let result = result.expect("an unlaunched profile is a destination");
    assert_eq!((result.imported, result.skipped), (0, 0));
    assert!(
        !profiles.join("default").exists(),
        "an existing profile is never created or removed here"
    );
}

#[tokio::test]
async fn a_new_profile_is_claimed_on_disk_before_any_secret_is_read() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let profiles = home.outside().join("profiles");
    let claimed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let keyring = {
        let claimed = claimed.clone();
        let directory = profiles.join("racer");
        HookKeyring(Box::new(move || {
            // Another writer creating the same profile now must find it taken.
            let taken = std::fs::create_dir(&directory)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::AlreadyExists);
            claimed.store(taken, std::sync::atomic::Ordering::SeqCst);
        }))
    };
    let importer = importer_with(&home, sink_without_browser(&profiles), Arc::new(keyring));
    let _ = importer
        .import(&input(Id::Chrome, "Default"), Target::New("racer"))
        .await;
    assert!(
        claimed.load(std::sync::atomic::Ordering::SeqCst),
        "the new profile's directory was claimed before the keyring was asked"
    );
}

#[tokio::test]
async fn a_new_profile_whose_directory_appeared_is_refused_and_left_alone() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let profiles = home.outside().join("profiles");
    write(&profiles.join("taken/marker"), "someone else's");
    let keyring = FakeKeyring::none();
    let importer = importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(keyring.clone()),
    );
    let error = importer
        .import(&input(Id::Chrome, "Default"), Target::New("taken"))
        .await
        .expect_err("taken");
    assert_eq!(error.reason(), Reason::SessionUnavailable);
    assert!(keyring.calls().is_empty());
    assert_eq!(
        std::fs::read_to_string(profiles.join("taken/marker")).expect("kept"),
        "someone else's"
    );
}

#[tokio::test]
async fn a_failed_import_into_a_new_profile_gives_its_empty_directory_back() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 1)]);
    std::fs::write(root.join("Default/Network/Cookies"), b"not a database").expect("corrupt");
    let profiles = home.outside().join("profiles");
    let importer = importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(FakeKeyring::none()),
    );
    let error = importer
        .import(&input(Id::Chrome, "Default"), Target::New("fresh"))
        .await
        .expect_err("unreadable");
    assert_eq!(error.reason(), Reason::ReadFailed);
    assert!(!profiles.join("fresh").exists());
}

#[test]
fn a_cancelled_import_holds_the_slot_until_its_blocking_work_ends() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    let keyring = GatedKeyring::new();
    // Declared after the runtime so it drops first: a failed assertion must not leave the
    // runtime waiting forever on the gated keyring thread.
    struct ReleaseOnDrop(GatedKeyring);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(keyring.clone());
    let sink = FakeSink::default();
    let importer = Arc::new(importer_with(
        &home,
        Arc::new(sink.clone()),
        Arc::new(keyring.clone()),
    ));
    let first = {
        let importer = importer.clone();
        runtime.spawn(async move {
            importer
                .import(&input(Id::Chrome, "Default"), Target::New("profile-a"))
                .await
        })
    };
    keyring.wait_entered();
    first.abort();
    let _ = runtime.block_on(first);
    // The first import's blocking read is still inside the keyring.
    let second =
        runtime.block_on(importer.import(&input(Id::Chrome, "Default"), Target::New("profile-b")));
    assert_eq!(
        second.expect_err("still busy").reason(),
        Reason::ReadFailed,
        "a cancelled import's detached work still holds the slot"
    );
    keyring.release();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let third = loop {
        let attempt = runtime
            .block_on(importer.import(&input(Id::Chrome, "Default"), Target::New("profile-c")));
        if attempt.is_ok() || std::time::Instant::now() > deadline {
            break attempt;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert!(keyring.finished.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(third.expect("free once the work ended").imported, 1);
    assert!(
        sink.written()
            .iter()
            .all(|(profile, _)| profile == "profile-c"),
        "the cancelled import wrote nothing"
    );
}

/// TS `getSession` failing is `sessionUnavailable`; a browser that cannot start is the same
/// failure here, not every cookie skipped. A new profile it was meant for is given back.
#[tokio::test]
async fn a_browser_that_cannot_start_fails_the_import_and_gives_the_new_profile_back() {
    let home = Home::new();
    chrome(
        &home,
        &[
            ChromiumRow::plain("a.com", "one", "1"),
            ChromiumRow::plain("b.com", "two", "2"),
        ],
    );
    let profiles = home.outside().join("profiles");
    let importer = importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(FakeKeyring::none()),
    );
    let error = importer
        .import(&input(Id::Chrome, "Default"), Target::New("fresh"))
        .await
        .expect_err("no browser to write with");
    assert_eq!(error.reason(), Reason::SessionUnavailable);
    assert!(!profiles.join("fresh").exists());
    // An existing profile fails the same way and is left where it is.
    std::fs::create_dir_all(profiles.join("kept")).expect("existing profile");
    let error = importer
        .import(&input(Id::Chrome, "Default"), Target::Existing("kept"))
        .await
        .expect_err("no browser to write with");
    assert_eq!(error.reason(), Reason::SessionUnavailable);
    assert!(profiles.join("kept").is_dir());
}

/// The wizard saves a new profile only when cookies were imported (`importBrowserCookiesIntoTarget`),
/// so a new profile that received none is given back rather than left unlisted on disk.
#[tokio::test]
async fn a_new_profile_that_received_no_cookie_is_given_back() {
    let home = Home::new();
    chrome(&home, &[]);
    let profiles = home.outside().join("profiles");
    let result = importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(FakeKeyring::none()),
    )
    .import(&input(Id::Chrome, "Default"), Target::New("fresh"))
    .await
    .expect("nothing to import is not a failure");
    assert_eq!((result.imported, result.skipped), (0, 0));
    assert!(!profiles.join("fresh").exists());

    // Every cookie refused by the destination: the same.
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "reject-me", "1")]);
    let sink = FakeSink::default();
    sink.log
        .lock()
        .unwrap()
        .reject_names
        .insert("reject-me".into());
    let result = importer(&home, &sink, &FakeKeyring::none())
        .import(&input(Id::Chrome, "Default"), Target::New("p"))
        .await
        .expect("import");
    assert_eq!((result.imported, result.skipped), (0, 1));
    assert_eq!(sink.log.lock().unwrap().abandoned, ["p"]);
}

/// An import dropped after it claimed a new profile gives the still-empty directory back, so
/// the next attempt can claim it.
#[test]
fn a_dropped_import_gives_its_still_empty_new_profile_back() {
    let home = Home::new();
    chrome(&home, &[ChromiumRow::plain("a.com", "one", "1")]);
    let profiles = home.outside().join("profiles");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("rt");
    let keyring = GatedKeyring::new();
    // Declared after the runtime so it drops first (see the single-flight test).
    struct ReleaseOnDrop(GatedKeyring);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            self.0.release();
        }
    }
    let _release = ReleaseOnDrop(keyring.clone());
    let importer = Arc::new(importer_with(
        &home,
        sink_without_browser(&profiles),
        Arc::new(keyring.clone()),
    ));
    let first = {
        let importer = importer.clone();
        runtime.spawn(async move {
            importer
                .import(&input(Id::Chrome, "Default"), Target::New("fresh"))
                .await
        })
    };
    keyring.wait_entered();
    assert!(
        profiles.join("fresh").is_dir(),
        "claimed before the keyring"
    );
    first.abort();
    let _ = runtime.block_on(first);
    assert!(!profiles.join("fresh").exists());
}
