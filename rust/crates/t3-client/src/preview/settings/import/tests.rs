//! The import action against a fake host: what it asks the host for, what it saves, and what it
//! refuses.
use super::*;
use crate::{
    platform::{HostReply, PlatformError},
    preview::{
        browser_import::{BrowserImportHostReply, WizardTarget},
        settings::tests::{CLEAR, Fixture},
    },
};
use serde_json::{Value, json};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString as Text,
    browser_import::{BrowserImportResult, BrowserImportSourceProfile},
};

fn host_id() -> EnvironmentId {
    EnvironmentId("host".into())
}

fn source() -> BrowserImportSource {
    BrowserImportSource {
        id: BrowserImportSourceId::Firefox,
        name: Text("Firefox".into()),
        profiles: vec![BrowserImportSourceProfile {
            directory: Text("abc.default".into()),
            name: Text("default".into()),
            cookie_count: None,
        }],
        unavailable: None,
    }
}

fn imported(count: i64) -> Result<HostReply, PlatformError> {
    Ok(HostReply::Document(
        serde_json::to_value(BrowserImportHostReply::Imported(BrowserImportResult {
            imported: count,
            skipped: 1,
            skipped_domains: vec!["a.com".into()],
        }))
        .expect("encode"),
    ))
}

fn new_target() -> WizardTarget {
    WizardTarget::New {
        profile_id: "profile-new".into(),
    }
}

fn fixture() -> Fixture {
    let mut fixture = Fixture::new("default");
    fixture
        .pool
        .run_until(fixture.client.composer_preferences().load())
        .expect("load settings");
    fixture
}

fn run(fixture: &mut Fixture, target: WizardTarget) -> Result<ImportOutcome, ClientError> {
    let service = fixture.client.browser_settings();
    let action = service.bind_import(&host_id(), &source(), "abc.default", target)?;
    fixture.pool.run_until(service.run_import(action))
}

fn requests(fixture: &Fixture) -> Vec<BrowserImportRequest> {
    fixture.host.platform().fake.import_requests()
}

#[test]
fn a_new_profile_is_saved_after_the_host_imported_into_it() {
    let mut fixture = fixture();
    fixture.host.platform().fake.push_host(imported(3));
    let outcome = run(&mut fixture, new_target()).expect("import");
    assert_eq!(
        outcome,
        ImportOutcome::Imported {
            imported: 3,
            skipped: 1,
            skipped_domains: vec!["a.com".into()],
            target_name: "Firefox".into()
        }
    );
    let saved = fixture.stored_settings().browser_profiles;
    assert_eq!(
        saved.last().map(|p| (p.id.as_str(), p.name.as_str())),
        Some(("profile-new", "Firefox"))
    );
    assert_eq!(
        requests(&fixture),
        vec![BrowserImportRequest {
            source_id: BrowserImportSourceId::Firefox,
            source_profile_directory: "abc.default".into(),
            target_profile_id: "profile-new".into(),
            new_profile: true,
        }]
    );
}

#[test]
fn a_new_profile_takes_a_unique_name() {
    let mut fixture = fixture();
    fixture
        .pool
        .run_until(fixture.client.composer_preferences().update(|settings| {
            settings.browser_profiles.push(BrowserProfile {
                id: "firefox-1".into(),
                name: "Firefox".into(),
                kind: BrowserProfileKind::Persistent,
            });
        }))
        .expect("seed");
    fixture.host.platform().fake.push_host(imported(1));
    run(&mut fixture, new_target()).expect("import");
    assert_eq!(
        fixture
            .stored_settings()
            .browser_profiles
            .last()
            .map(|p| p.name.clone())
            .as_deref(),
        Some("Firefox 2")
    );
}

#[test]
fn an_import_that_found_nothing_saves_no_profile() {
    let mut fixture = fixture();
    let before = fixture.stored_settings().browser_profiles.len();
    fixture.host.platform().fake.push_host(imported(0));
    let outcome = run(&mut fixture, new_target()).expect("import");
    assert!(matches!(
        outcome,
        ImportOutcome::Imported { imported: 0, .. }
    ));
    assert_eq!(fixture.stored_settings().browser_profiles.len(), before);
}

#[test]
fn an_existing_profile_is_merged_into_and_reported_by_name() {
    let mut fixture = fixture();
    fixture.host.platform().fake.push_host(imported(2));
    let outcome = run(
        &mut fixture,
        WizardTarget::Existing {
            profile_id: "work".into(),
            name: "Work".into(),
        },
    )
    .expect("import");
    assert!(
        matches!(&outcome, ImportOutcome::Imported { target_name, .. } if target_name == "Work")
    );
    assert_eq!(
        fixture.stored_settings().browser_profiles.len(),
        1,
        "no profile is added"
    );
    assert!(!requests(&fixture)[0].new_profile);
}

#[test]
fn a_target_the_profile_list_no_longer_has_is_refused_without_calling_the_host() {
    let mut fixture = fixture();
    let service = fixture.client.browser_settings();
    let missing = service.bind_import(
        &host_id(),
        &source(),
        "abc.default",
        WizardTarget::Existing {
            profile_id: "gone".into(),
            name: "Gone".into(),
        },
    );
    assert!(matches!(missing, Err(ClientError::SessionChanged)));
    // Bound while it existed, removed before the import runs.
    let action = service
        .bind_import(
            &host_id(),
            &source(),
            "abc.default",
            WizardTarget::Existing {
                profile_id: "work".into(),
                name: "Work".into(),
            },
        )
        .expect("bind");
    fixture
        .pool
        .run_until(
            fixture
                .client
                .composer_preferences()
                .update(|settings| settings.browser_profiles.clear()),
        )
        .expect("remove");
    fixture.host.platform().fake.push_host(imported(1));
    let outcome = fixture.pool.run_until(service.run_import(action));
    assert!(
        matches!(outcome, Err(ClientError::SessionChanged)),
        "{outcome:?}"
    );
    assert!(requests(&fixture).is_empty());
}

#[test]
fn a_source_profile_the_wizard_did_not_list_is_refused() {
    let fixture = fixture();
    let result = fixture.client.browser_settings().bind_import(
        &host_id(),
        &source(),
        "../../etc",
        new_target(),
    );
    assert!(matches!(result, Err(ClientError::SessionChanged)));
}

#[test]
fn a_replaced_session_refuses_before_anything_is_sent_and_nothing_is_replayed() {
    let mut fixture = fixture();
    let service = fixture.client.browser_settings();
    let action = service
        .bind_import(&host_id(), &source(), "abc.default", new_target())
        .expect("bind");
    fixture
        .client
        .client(&host_id())
        .expect("host")
        .session()
        .expect("session")
        .invalidate();
    fixture.host.platform().fake.push_host(imported(1));
    let outcome = fixture.pool.run_until(service.run_import(action));
    assert!(
        matches!(outcome, Err(ClientError::SessionChanged)),
        "{outcome:?}"
    );
    assert!(
        requests(&fixture).is_empty(),
        "NotSent maps to SessionChanged and the host was never asked"
    );
    assert!(
        fixture
            .stored_settings()
            .browser_profiles
            .iter()
            .all(|p| p.id != "profile-new")
    );
}

#[test]
fn an_unavailable_browser_capability_refuses_the_binding() {
    let fixture = fixture();
    fixture.set_host_browser_capability(false);
    let result = fixture.client.browser_settings().bind_import(
        &host_id(),
        &source(),
        "abc.default",
        new_target(),
    );
    assert!(matches!(result, Err(ClientError::SessionChanged)));
}

#[test]
fn losing_the_session_after_the_host_imported_is_delivery_unknown_and_is_never_replayed() {
    let mut fixture = fixture();
    let session = fixture
        .client
        .client(&host_id())
        .expect("host")
        .session()
        .expect("session");
    fixture
        .host
        .platform()
        .fake
        .on_import(move |_| session.invalidate());
    fixture.host.platform().fake.push_host(imported(2));
    let outcome = run(&mut fixture, new_target());
    assert!(
        matches!(outcome, Err(ClientError::DeliveryUnknown)),
        "{outcome:?}"
    );
    assert_eq!(
        requests(&fixture).len(),
        1,
        "the host was asked exactly once"
    );
    assert!(
        fixture.host.calls(CLEAR).is_empty(),
        "uncertain data is not cleared blindly"
    );
    assert!(
        fixture
            .stored_settings()
            .browser_profiles
            .iter()
            .all(|p| p.id != "profile-new")
    );
}

#[test]
fn a_profile_cap_reached_during_the_import_discards_the_imported_data_once() {
    let mut fixture = fixture();
    fixture.host.reply(CLEAR, Ok(Value::Null));
    // The cap is reached while the host works: the hook rewrites the stored settings, which the
    // registration write reads fresh.
    let fake = fixture.host.platform().fake;
    let key = fixture.key.clone();
    let writer = fake.clone();
    let filler = move |_: &BrowserImportRequest| {
        use crate::{
            persistence::Record,
            platform::{Storage, StorageArea, StorageWrite},
        };
        use futures::FutureExt;
        let bytes = fake
            .get(StorageArea::Ordinary, key.clone())
            .now_or_never()
            .expect("ready")
            .expect("read")
            .expect("stored");
        let mut settings =
            serde_json::from_slice::<Record<t3_contracts::settings::ClientSettingsSchema>>(&bytes)
                .expect("decode")
                .payload;
        while settings.browser_profiles.len() < BROWSER_PROFILE_MAX_COUNT {
            let id = format!("filler-{}", settings.browser_profiles.len());
            settings.browser_profiles.push(BrowserProfile {
                name: id.clone(),
                id,
                kind: BrowserProfileKind::Persistent,
            });
        }
        let record = Record::new(&key.namespace, None, &key.record, 1, settings);
        writer
            .write(
                StorageArea::Ordinary,
                vec![StorageWrite {
                    key: key.clone(),
                    value: Some(serde_json::to_vec(&record).expect("encode")),
                }],
            )
            .now_or_never()
            .expect("ready")
            .expect("write");
    };
    fixture.host.platform().fake.on_import(filler);
    fixture.host.platform().fake.push_host(imported(2));
    let outcome = run(&mut fixture, new_target()).expect("outcome");
    assert_eq!(
        outcome,
        ImportOutcome::Blocked {
            reason: Reason::ProfileLimitReached,
            message: None
        }
    );
    assert_eq!(fixture.host.calls(CLEAR).len(), 1);
    assert_eq!(
        fixture.host.calls(CLEAR)[0]["profileId"],
        json!("profile-new")
    );
    assert_eq!(requests(&fixture).len(), 1);
}

#[test]
fn a_full_profile_list_blocks_a_new_profile_before_the_host_is_asked() {
    let mut fixture = fixture();
    fixture
        .pool
        .run_until(fixture.client.composer_preferences().update(|settings| {
            while settings.browser_profiles.len() < BROWSER_PROFILE_MAX_COUNT {
                let id = format!("filler-{}", settings.browser_profiles.len());
                settings.browser_profiles.push(BrowserProfile {
                    name: id.clone(),
                    id,
                    kind: BrowserProfileKind::Persistent,
                });
            }
        }))
        .expect("fill");
    fixture.host.platform().fake.push_host(imported(1));
    let outcome = run(&mut fixture, new_target()).expect("outcome");
    assert_eq!(
        outcome,
        ImportOutcome::Blocked {
            reason: Reason::ProfileLimitReached,
            message: None
        }
    );
    assert!(requests(&fixture).is_empty());
}

fn deny_cookie_import(fixture: &Fixture) {
    let store = fixture.client.store();
    let state = store.snapshot();
    let current = &state.environments[&host_id()];
    let mut config = (**current.config.as_ref().expect("config")).clone();
    config.managed_policy = Some(
        serde_json::from_value(json!({"organization":"Acme","lockedSettings":[],"limits":{"browserCookieImport":false}}))
            .expect("policy"),
    );
    assert!(store.set_config(&host_id(), current.session, config));
}

#[test]
fn a_managed_policy_denial_is_shown_and_stops_the_import_before_the_host() {
    let mut fixture = fixture();
    assert_eq!(
        fixture.client.browser_settings().import_denial(&host_id()),
        None
    );
    deny_cookie_import(&fixture);
    assert_eq!(
        fixture
            .client
            .browser_settings()
            .import_denial(&host_id())
            .as_deref(),
        Some("Acme's policy does not allow importing browser cookies.")
    );
    fixture.host.platform().fake.push_host(imported(1));
    let outcome = run(&mut fixture, new_target()).expect("outcome");
    assert_eq!(
        outcome,
        ImportOutcome::Blocked {
            reason: Reason::ReadFailed,
            message: Some("Acme's policy does not allow importing browser cookies.".into())
        }
    );
    assert!(requests(&fixture).is_empty());
}

#[test]
fn host_refusals_and_failures_become_blocked_outcomes_that_save_nothing() {
    let cases: Vec<(Result<HostReply, PlatformError>, Reason)> = vec![
        (
            Ok(HostReply::Document(
                json!({"kind":"refused","reason":"browserRunning"}),
            )),
            Reason::BrowserRunning,
        ),
        (
            Err(PlatformError::Unsupported("no import".into())),
            Reason::UnsupportedPlatform,
        ),
        (
            Err(PlatformError::Network("boom".into())),
            Reason::ReadFailed,
        ),
        (
            Ok(HostReply::Document(json!({"kind":"unknown"}))),
            Reason::ReadFailed,
        ),
        (Ok(HostReply::Unit), Reason::ReadFailed),
    ];
    for (reply, reason) in cases {
        let mut fixture = fixture();
        fixture.host.platform().fake.push_host(reply);
        let outcome = run(&mut fixture, new_target()).expect("outcome");
        assert_eq!(
            outcome,
            ImportOutcome::Blocked {
                reason,
                message: None
            }
        );
        assert_eq!(fixture.stored_settings().browser_profiles.len(), 1);
        assert_eq!(requests(&fixture).len(), 1, "never replayed");
    }
}

#[test]
fn sources_come_from_the_host_listing() {
    let mut fixture = fixture();
    let listing = serde_json::to_value(vec![source()]).expect("encode");
    fixture
        .host
        .platform()
        .fake
        .push_host(Ok(HostReply::Document(listing)));
    let sources = fixture
        .pool
        .run_until(fixture.client.browser_settings().import_sources())
        .expect("sources");
    assert_eq!(sources, vec![source()]);
    fixture
        .host
        .platform()
        .fake
        .push_host(Err(PlatformError::Unsupported("x".into())));
    assert!(
        fixture
            .pool
            .run_until(fixture.client.browser_settings().import_sources())
            .is_err()
    );
}

#[test]
fn only_the_local_environment_can_receive_imported_cookies() {
    // The host writes the cookies on this machine, so a paired remote environment is never a
    // destination, whatever the settings page has selected.
    let fixture = fixture();
    assert_eq!(fixture.client.browser_settings().import_destination(), None);
}

#[test]
fn an_existing_target_removed_while_the_host_worked_is_unreadable_not_imported() {
    let mut fixture = fixture();
    let preferences = fixture.client.composer_preferences();
    fixture.host.platform().fake.on_import(move |_| {
        use futures::FutureExt;
        preferences
            .update(|settings| {
                settings
                    .browser_profiles
                    .retain(|profile| profile.id != "work")
            })
            .now_or_never()
            .expect("ready")
            .expect("remove");
    });
    fixture.host.platform().fake.push_host(imported(2));
    let target = WizardTarget::Existing {
        profile_id: "work".into(),
        name: "Work".into(),
    };
    let outcome = run(&mut fixture, target).expect("outcome");
    assert_eq!(
        outcome,
        ImportOutcome::Blocked {
            reason: Reason::ReadFailed,
            message: None
        }
    );
    assert_eq!(requests(&fixture).len(), 1);
}

#[test]
fn a_reconnected_session_refuses_an_action_bound_to_the_old_one() {
    // The new session is connected and the browser is available again, so only the binding
    // can tell that the user confirmed this import against the session that was replaced.
    let mut fixture = fixture();
    let service = fixture.client.browser_settings();
    let action = service
        .bind_import(&host_id(), &source(), "abc.default", new_target())
        .expect("bind");
    fixture
        .host
        .reply(super::super::tests::REPORT, Ok(Value::Null));
    fixture
        .host
        .reply(super::super::tests::REPORT, Ok(Value::Null));
    fixture
        .pool
        .run_until(fixture.client.reconnect(&host_id()))
        .expect("reconnect");
    fixture.pool.run_until_stalled();
    assert!(matches!(
        service.compatibility(&host_id()),
        super::BrowserCompatibility::Available(_)
    ));
    fixture.host.platform().fake.push_import_reply(imported(1));
    let outcome = fixture.pool.run_until(service.run_import(action));
    assert!(
        matches!(outcome, Err(ClientError::SessionChanged)),
        "{outcome:?}"
    );
    assert!(requests(&fixture).is_empty(), "the host was never asked");
}
