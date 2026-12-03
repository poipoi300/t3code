use crate::support::*;
use t3_contracts::browser_import::{
    BrowserImportSourceId as Id, BrowserImportUnavailableReason as Unavailable,
};
use t3_preview::browser_import::{
    discovery::{is_safe_profile_directory, unavailable_reason},
    sources::{HostPlatform, PathContext, definition},
};

fn dirs(home: &Home, id: Id) -> Vec<(String, String, Option<i64>)> {
    let source = definition(id).expect("source");
    t3_preview::browser_import::discovery::list_source_profiles(source, &home.context())
        .into_iter()
        .map(|profile| {
            (
                profile.directory.0,
                profile.name.0,
                profile.cookie_count.flatten(),
            )
        })
        .collect()
}

#[test]
fn chromium_profiles_come_from_local_state_in_file_order_with_cookie_counts() {
    let home = Home::new();
    chrome_tree(
        &home,
        &[
            ("Default", "Person 1", 2),
            ("Profile 2", "Work", 0),
            ("Profile 10", "Late", 1),
        ],
    );
    assert_eq!(
        dirs(&home, Id::Chrome),
        vec![
            ("Default".into(), "Person 1".into(), Some(2)),
            ("Profile 2".into(), "Work".into(), Some(0)),
            ("Profile 10".into(), "Late".into(), Some(1)),
        ]
    );
}

#[test]
fn chromium_without_local_state_lists_directories_that_hold_a_cookie_database() {
    let home = Home::new();
    let root = home.config().join("google-chrome");
    simple_chromium_database(&root.join("Default/Network/Cookies"), 1);
    simple_chromium_database(&root.join("Profile 1/Cookies"), 3);
    mkdir(&root.join("Crashpad"));
    assert_eq!(
        dirs(&home, Id::Chrome),
        vec![
            ("Default".into(), "Default".into(), Some(1)),
            ("Profile 1".into(), "Profile 1".into(), Some(3)),
        ]
    );
}

#[test]
fn chromium_prefers_the_network_database_over_the_pre_96_file() {
    let home = Home::new();
    let root = chrome_tree(&home, &[("Default", "One", 4)]);
    simple_chromium_database(&root.join("Default/Cookies"), 9);
    assert_eq!(dirs(&home, Id::Chrome)[0].2, Some(4));
}

#[test]
fn local_state_names_with_traversal_are_never_listed() {
    for hostile in ["..", ".", "../outside", "a/b", "a\\\\b", ""] {
        assert!(!is_safe_profile_directory(hostile), "{hostile:?}");
    }
    let home = Home::new();
    let root = home.config().join("google-chrome");
    write(
        &root.join("Local State"),
        r#"{"profile":{"info_cache":{"../outside":{"name":"Evil"},"..":{"name":"Up"},"Default":{"name":"Fine"}}}}"#,
    );
    simple_chromium_database(&root.join("Default/Network/Cookies"), 1);
    simple_chromium_database(&home.outside().join("Network/Cookies"), 5);
    assert_eq!(
        dirs(&home, Id::Chrome),
        vec![("Default".into(), "Fine".into(), Some(1))]
    );
}

#[test]
fn firefox_lists_profile_blocks_only_and_skips_install_sections() {
    let home = Home::new();
    firefox_tree(
        &home,
        &[
            (
                "abc.default-release",
                "default-release",
                vec![FirefoxRow::new(".a.com", "k", "v")],
            ),
            ("xyz.work", "work", vec![]),
        ],
    );
    let listed = dirs(&home, Id::Firefox);
    assert_eq!(
        listed,
        vec![
            (
                "abc.default-release".into(),
                "default-release".into(),
                Some(1)
            ),
            ("xyz.work".into(), "work".into(), Some(0)),
        ]
    );
}

#[test]
fn firefox_counts_default_container_cookies_only() {
    let home = Home::new();
    let mut container = FirefoxRow::new("b.com", "c", "v");
    container.origin_attributes = "^userContextId=2";
    firefox_tree(
        &home,
        &[(
            "p.default",
            "p",
            vec![FirefoxRow::new("a.com", "k", "v"), container],
        )],
    );
    assert_eq!(dirs(&home, Id::Firefox)[0].2, Some(1));
}

#[test]
fn firefox_ignores_declared_profiles_without_a_database_and_scans_instead() {
    let home = Home::new();
    let root = home.path().join(".mozilla/firefox");
    write(
        &root.join("profiles.ini"),
        "[Profile0]\nName=ghost\nIsRelative=1\nPath=ghost.default\n",
    );
    create_firefox_database(&root.join("real.default/cookies.sqlite"), 16, &[]);
    assert_eq!(dirs(&home, Id::Firefox)[0].0, "real.default");
}

#[test]
fn firefox_rejects_invalid_is_relative_and_nul_and_escaping_paths() {
    let home = Home::new();
    let root = home.path().join(".mozilla/firefox");
    create_firefox_database(&root.join("ok.default/cookies.sqlite"), 16, &[]);
    create_firefox_database(
        &home.outside().join("cookies.sqlite"),
        16,
        &[FirefoxRow::new("x.com", "k", "v")],
    );
    let outside = home.outside().to_string_lossy().into_owned();
    write(
        &root.join("profiles.ini"),
        &format!(
            "[Profile0]\nName=ok\nPath=ok.default\n\n\
             [Profile1]\nName=bad flag\nIsRelative=2\nPath=ok.default\n\n\
             [Profile2]\nName=escape\nIsRelative=1\nPath=../../../outside\n\n\
             [Profile3]\nName=absolute outside\nIsRelative=0\nPath={outside}\n\n\
             [Profile4]\nName=relative absolute\nIsRelative=1\nPath={outside}\n\n\
             [Profile5]\nName=nul\nIsRelative=1\nPath=ok.default\u{0}\n"
        ),
    );
    assert_eq!(
        dirs(&home, Id::Firefox),
        vec![("ok.default".into(), "ok".into(), Some(0))]
    );
}

#[test]
fn firefox_absolute_profile_inside_a_known_root_is_accepted() {
    let home = Home::new();
    let root = home.path().join(".mozilla/firefox");
    create_firefox_database(&root.join("in.default/cookies.sqlite"), 16, &[]);
    write(
        &root.join("profiles.ini"),
        &format!(
            "[Profile0]\nName=in\nIsRelative=0\nPath={}\n",
            root.join("in.default").display()
        ),
    );
    assert_eq!(dirs(&home, Id::Firefox)[0].0, "in.default");
}

#[test]
fn snap_and_flatpak_installs_are_listed_with_absolute_directories_once() {
    let home = Home::new();
    let snap = home.path().join("snap/firefox/common/.mozilla/firefox");
    create_firefox_database(&snap.join("snap.default/cookies.sqlite"), 16, &[]);
    firefox_tree(&home, &[("main.default", "main", vec![])]);
    let listed = dirs(&home, Id::Firefox);
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].0, "main.default");
    assert_eq!(listed[1].0, snap.join("snap.default").to_string_lossy());

    let zen = home.path().join(".zen");
    create_firefox_database(&zen.join("z.default/cookies.sqlite"), 16, &[]);
    let zen_listed = dirs(&home, Id::Zen);
    assert_eq!(zen_listed[0].0, zen.join("z.default").to_string_lossy());
}

#[test]
fn availability_distinguishes_missing_unsupported_and_empty_installs() {
    let home = Home::new();
    let context = home.context();
    let state = |id| unavailable_reason(definition(id).expect("source"), &context);
    assert_eq!(state(Id::Chrome), Some(Unavailable::NotInstalled));
    // An installer's empty directory is not an installation.
    mkdir(&home.config().join("google-chrome/Default"));
    assert_eq!(state(Id::Chrome), Some(Unavailable::NotInstalled));
    assert_eq!(state(Id::Arc), Some(Unavailable::UnsupportedPlatform));
    assert_eq!(state(Id::Safari), Some(Unavailable::UnsupportedPlatform));
    chrome_tree(&home, &[("Default", "One", 0)]);
    assert_eq!(state(Id::Chrome), None);
}

#[test]
fn every_source_is_unsupported_off_linux() {
    let home = Home::new();
    chrome_tree(&home, &[("Default", "One", 0)]);
    for platform in [HostPlatform::MacOs, HostPlatform::Windows] {
        let home_path = home.path().to_string_lossy().into_owned();
        let context = PathContext::from_env(platform, move |name| {
            (name == "HOME").then(|| home_path.clone())
        });
        assert_eq!(
            unavailable_reason(definition(Id::Chrome).expect("source"), &context),
            Some(Unavailable::UnsupportedPlatform)
        );
    }
}

#[test]
fn xdg_config_home_and_chrome_config_home_must_be_absolute() {
    let home = Home::new();
    let path = home.path().to_string_lossy().into_owned();
    let relative = PathContext::from_env(HostPlatform::Linux, |name| match name {
        "HOME" => Some(path.clone()),
        "XDG_CONFIG_HOME" => Some("relative/config".into()),
        "CHROME_CONFIG_HOME" => Some("relative/chrome".into()),
        _ => None,
    });
    assert_eq!(relative.linux_config_home, home.path().join(".config"));
    assert_eq!(
        relative.linux_chrome_config_home,
        home.path().join(".config")
    );
    let chrome = home.outside().join("chrome-config");
    let chrome_path = chrome.to_string_lossy().into_owned();
    let custom = PathContext::from_env(HostPlatform::Linux, |name| match name {
        "HOME" => Some(path.clone()),
        "CHROME_CONFIG_HOME" => Some(chrome_path.clone()),
        _ => None,
    });
    assert_eq!(custom.linux_chrome_config_home, chrome);
}

#[test]
fn a_firefox_profile_at_the_root_itself_is_listed_as_dot_and_can_be_imported() {
    let home = Home::new();
    let root = home.path().join(".mozilla/firefox");
    create_firefox_database(
        &root.join("cookies.sqlite"),
        16,
        &[FirefoxRow::new("x.com", "k", "v")],
    );
    write(
        &root.join("profiles.ini"),
        "[Profile0]\nName=RootSelf\nIsRelative=1\nPath=.\n",
    );
    // `Sources.ts` keeps `path.normalize(".")`, which is ".".
    assert_eq!(
        dirs(&home, Id::Firefox),
        vec![(".".into(), "RootSelf".into(), Some(1))]
    );
    let input: t3_contracts::browser_import::BrowserImportInput = serde_json::from_value(
        serde_json::json!({"sourceId":"firefox","sourceProfileDirectory":".","targetProfileId":"p"}),
    )
    .expect("the listed directory is a valid request");
    let sink = FakeSink::default();
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt")
        .block_on(importer(&home, &sink, &FakeKeyring::none()).import(
            &input,
            t3_preview::browser_import::importer::Target::New("p"),
        ))
        .expect("imported");
    assert_eq!(result.imported, 1);
}
