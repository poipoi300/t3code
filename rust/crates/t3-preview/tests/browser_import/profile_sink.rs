//! The real destination: a headless Chromium writing an isolated profile directory.
//!
//! Needs the Playwright headless shell (`~/.cache/ms-playwright/chromium_headless_shell-*`).
//! Without it the tests say so and stop; set `T3_REQUIRE_CHROMIUM=1` to make that a failure.
use crate::support::*;
use std::path::PathBuf;
use t3_preview::browser_import::{
    cookies::{ImportedCookie, SameSite, Secret, read_chromium},
    decrypt::KeyMaterial,
    importer::{CookieSink, Target},
    profile_sink::{ChromiumProfileSink, profile_directory_name},
};

fn headless_shell() -> Option<PathBuf> {
    let cache = PathBuf::from(std::env::var_os("HOME")?).join(".cache/ms-playwright");
    let mut shells: Vec<PathBuf> = std::fs::read_dir(cache)
        .ok()?
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("chromium_headless_shell-")
        })
        .map(|entry| {
            entry
                .path()
                .join("chrome-headless-shell-linux64/chrome-headless-shell")
        })
        .filter(|path| path.is_file())
        .collect();
    shells.sort();
    shells.pop()
}

macro_rules! chromium {
    () => {
        match headless_shell() {
            Some(path) => path,
            None => {
                assert!(
                    std::env::var_os("T3_REQUIRE_CHROMIUM").is_none(),
                    "T3_REQUIRE_CHROMIUM is set but no headless shell is installed"
                );
                eprintln!("skipped: no Playwright headless shell installed");
                return;
            }
        }
    };
}

fn cookie(name: &str, value: &str) -> ImportedCookie {
    ImportedCookie {
        url: "https://example.com/".into(),
        name: name.into(),
        value: Secret::new(value.into()),
        domain: None,
        path: "/".into(),
        secure: true,
        http_only: true,
        expiration_date: Some(4_000_000_000),
        same_site: SameSite::Lax,
    }
}

#[test]
fn directory_names_match_the_servers_encoding() {
    assert_eq!(profile_directory_name("profile-abc"), "profile-abc");
    assert_eq!(profile_directory_name("a b/c"), "a%20b%2Fc");
    assert_eq!(profile_directory_name(".."), "%2E%2E");
    assert_eq!(profile_directory_name("."), "%2E");
    assert_eq!(profile_directory_name("../x"), "..%2Fx");
}

#[tokio::test]
async fn a_symlink_or_file_in_the_profile_place_is_not_a_profile() {
    let dir = tempfile::tempdir().expect("dir");
    let profiles = dir.path().join("profiles");
    mkdir(&profiles);
    std::os::unix::fs::symlink(dir.path(), profiles.join("linked")).expect("link");
    write(&profiles.join("file"), "x");
    let sink = ChromiumProfileSink::new("/nonexistent".into(), profiles.clone());
    for taken in ["linked", "file"] {
        assert!(sink.prepare(Target::Existing(taken)).await.is_err());
        assert!(sink.prepare(Target::New(taken)).await.is_err());
    }
    // Never opened yet is still a profile the user has; a new one is claimed on disk.
    assert_eq!(sink.prepare(Target::Existing("absent")).await, Ok(()));
    assert!(!profiles.join("absent").exists());
    assert_eq!(sink.prepare(Target::New("fresh")).await, Ok(()));
    assert!(profiles.join("fresh").is_dir());
    assert!(
        sink.prepare(Target::New("fresh")).await.is_err(),
        "claimed once"
    );
    sink.abandon("fresh").await;
    assert!(!profiles.join("fresh").exists());
}

#[tokio::test]
async fn a_missing_browser_fails_the_write_without_creating_the_profile() {
    let dir = tempfile::tempdir().expect("dir");
    let profiles = dir.path().join("profiles");
    let sink = ChromiumProfileSink::new("/nonexistent".into(), profiles.clone());
    assert!(sink.set("profile-x", &cookie("a", "1")).await.is_err());
    assert!(!profiles.join("profile-x").exists());
}

#[tokio::test]
async fn cookies_land_in_the_destination_profile_and_nowhere_else() {
    let executable = chromium!();
    let dir = tempfile::tempdir().expect("dir");
    let profiles = dir.path().join("profiles");
    let sink = ChromiumProfileSink::new(executable, profiles.clone()).without_sandbox();
    assert_eq!(sink.prepare(Target::New("profile-new")).await, Ok(()));
    sink.set("profile-new", &cookie("session", "value-1"))
        .await
        .expect("set");
    let mut host_only = cookie("domain", "value-2");
    host_only.domain = Some(".example.com".into());
    host_only.same_site = SameSite::Unspecified;
    host_only.secure = false;
    host_only.http_only = false;
    host_only.url = "http://example.com/".into();
    sink.set("profile-new", &host_only)
        .await
        .expect("set domain cookie");
    sink.flush("profile-new").await.expect("flush");
    sink.finish("profile-new").await;
    assert!(sink.prepare(Target::New("profile-new")).await.is_err());
    assert_eq!(sink.prepare(Target::Existing("profile-new")).await, Ok(()));

    // The only directory created is the destination profile.
    let created: Vec<_> = std::fs::read_dir(&profiles)
        .expect("profiles")
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(created, vec![std::ffi::OsString::from("profile-new")]);

    // Chromium stored them with the fixed-key encryption the preview browser reads.
    // The headless shell keeps it in `Default/Cookies`; full Chromium 96+ under `Network/`.
    let database = ["Default/Network/Cookies", "Default/Cookies"]
        .iter()
        .map(|name| profiles.join("profile-new").join(name))
        .find(|path| path.is_file())
        .expect("a cookie database");
    let read =
        read_chromium(&at(&database), &KeyMaterial::linux(Ok(None))).unwrap_or_else(|error| {
            panic!(
                "read back {error:?}: {:?}",
                snapshot_tree(&profiles).keys().collect::<Vec<_>>()
            )
        });
    let mut found: Vec<_> = read
        .cookies
        .iter()
        .map(|c| {
            (
                c.name.clone(),
                c.value.expose().to_owned(),
                c.secure,
                c.http_only,
            )
        })
        .collect();
    found.sort();
    assert_eq!(
        found,
        vec![
            ("domain".into(), "value-2".into(), false, false),
            ("session".into(), "value-1".into(), true, true)
        ]
    );
}

#[tokio::test]
async fn a_profile_another_browser_holds_is_refused() {
    let executable = chromium!();
    let dir = tempfile::tempdir().expect("dir");
    let profiles = dir.path().join("profiles");
    mkdir(&profiles.join("profile-busy"));
    std::os::unix::fs::symlink(
        format!(
            "{}-{}",
            t3_preview::browser_import::lock::hostname(),
            std::process::id()
        ),
        profiles.join("profile-busy/SingletonLock"),
    )
    .expect("lock");
    let sink = ChromiumProfileSink::new(executable, profiles).without_sandbox();
    assert!(sink.set("profile-busy", &cookie("a", "1")).await.is_err());
}

/// A new profile is given back with whatever its browser wrote; a dropped import's guard only
/// takes it back while it is still empty, since a browser may still be writing to it.
#[tokio::test]
async fn a_given_back_profile_goes_whole_and_a_released_one_only_while_empty() {
    let dir = tempfile::tempdir().expect("dir");
    let profiles = dir.path().join("profiles");
    let outside = dir.path().join("outside");
    mkdir(&outside);
    write(&outside.join("keep"), "x");
    let sink = ChromiumProfileSink::new("/nonexistent".into(), profiles.clone());

    assert_eq!(sink.prepare(Target::New("abandoned")).await, Ok(()));
    let claimed = profiles.join("abandoned");
    mkdir(&claimed.join("Default"));
    write(&claimed.join("Default/Cookies"), "browser state");
    std::os::unix::fs::symlink(&outside, claimed.join("link")).expect("link");
    sink.abandon("abandoned").await;
    assert!(!claimed.exists());
    assert!(
        outside.join("keep").exists(),
        "a symlink inside is not followed"
    );

    assert_eq!(sink.prepare(Target::New("busy")).await, Ok(()));
    write(&profiles.join("busy/Local State"), "{}");
    sink.release_unused("busy");
    assert!(profiles.join("busy/Local State").exists());
    assert_eq!(sink.prepare(Target::New("empty")).await, Ok(()));
    sink.release_unused("empty");
    assert!(!profiles.join("empty").exists());
}
