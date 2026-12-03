use super::*;
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString as Text,
    browser_import::{BrowserImportSourceId, BrowserImportSourceProfile},
};

fn source(
    profiles: &[(&str, &str)],
    unavailable: Option<BrowserImportUnavailableReason>,
) -> BrowserImportSource {
    BrowserImportSource {
        id: BrowserImportSourceId::Helium,
        name: Text("Helium".into()),
        profiles: profiles
            .iter()
            .map(|(directory, name)| BrowserImportSourceProfile {
                directory: Text((*directory).into()),
                name: Text((*name).into()),
                cookie_count: None,
            })
            .collect(),
        unavailable: unavailable.map(Some),
    }
}

fn profiles(list: &[(&str, &str)]) -> Vec<WizardTargetProfile> {
    list.iter()
        .map(|(id, name)| WizardTargetProfile {
            id: (*id).into(),
            name: (*name).into(),
        })
        .collect()
}

#[test]
fn an_existing_profile_whose_id_is_new_is_an_existing_target() {
    let list = profiles(&[("new", "Existing new")]);
    let selection = initial_target_selection(false, &list);
    assert_eq!(
        selection,
        WizardTargetSelection::Existing {
            profile_id: "new".into()
        }
    );
    assert_eq!(
        resolve_wizard_target(&selection, "generated", &list),
        Some(WizardTarget::Existing {
            profile_id: "new".into(),
            name: "Existing new".into()
        })
    );
}

#[test]
fn a_target_that_is_no_longer_listed_is_rejected() {
    assert_eq!(
        resolve_wizard_target(
            &WizardTargetSelection::Existing {
                profile_id: "removed".into()
            },
            "generated",
            &profiles(&[("default", "Default")]),
        ),
        None
    );
}

#[test]
fn a_new_profile_is_preferred_when_one_can_be_created() {
    let list = profiles(&[("default", "Default")]);
    assert_eq!(
        initial_target_selection(true, &list),
        WizardTargetSelection::New
    );
    assert_eq!(
        initial_target_selection(false, &[]),
        WizardTargetSelection::New
    );
    assert_eq!(
        resolve_wizard_target(&WizardTargetSelection::New, "profile-1", &list),
        Some(WizardTarget::New {
            profile_id: "profile-1".into()
        })
    );
}

#[test]
fn availability_is_handled_before_profiles() {
    assert_eq!(
        initial_wizard_step(&source(
            &[],
            Some(BrowserImportUnavailableReason::NeedsKeychainApproval)
        )),
        WizardStep::Blocked {
            reason: BrowserImportFailureReason::NeedsKeychainApproval,
            message: None
        }
    );
    assert_eq!(
        initial_wizard_step(&source(
            &[("Default", "You")],
            Some(BrowserImportUnavailableReason::BrowserRunning)
        )),
        WizardStep::Quit
    );
    assert_eq!(
        initial_wizard_step(&source(
            &[("Default", "You")],
            Some(BrowserImportUnavailableReason::NeedsFullDiskAccess)
        )),
        WizardStep::FullDiskAccess {
            resume: Resume::Configure,
            checked: false
        }
    );
    assert_eq!(
        initial_wizard_step(&source(&[("Default", "You")], None)),
        WizardStep::Configure
    );
    assert_eq!(
        initial_wizard_step(&source(&[], None)),
        WizardStep::Blocked {
            reason: BrowserImportFailureReason::UnknownSourceProfile,
            message: None
        }
    );
}

#[test]
fn outcomes_map_to_steps() {
    let done = outcome_to_step(ImportOutcome::Imported {
        imported: 3,
        skipped: 1,
        skipped_domains: vec!["a.com".into()],
        target_name: "Helium".into(),
    });
    assert_eq!(
        done,
        WizardStep::Done {
            imported: 3,
            skipped: 1,
            skipped_domains: vec!["a.com".into()],
            target_name: "Helium".into()
        }
    );
    let blocked = |reason, message: Option<&str>| {
        outcome_to_step(ImportOutcome::Blocked {
            reason,
            message: message.map(str::to_owned),
        })
    };
    assert_eq!(
        blocked(BrowserImportFailureReason::BrowserRunning, None),
        WizardStep::Quit
    );
    assert_eq!(
        blocked(BrowserImportFailureReason::NeedsFullDiskAccess, None),
        WizardStep::FullDiskAccess {
            resume: Resume::Import,
            checked: true
        }
    );
    assert_eq!(
        blocked(
            BrowserImportFailureReason::ReadFailed,
            Some("Org's policy does not allow importing browser cookies.")
        ),
        WizardStep::Blocked {
            reason: BrowserImportFailureReason::ReadFailed,
            message: Some("Org's policy does not allow importing browser cookies.".into())
        }
    );
}

#[test]
fn the_wizard_cannot_be_closed_while_importing() {
    assert!(!can_close_wizard(&WizardStep::Importing));
    assert!(can_close_wizard(&WizardStep::Configure));
    assert!(can_close_wizard(&WizardStep::Quit));
}

#[test]
fn a_refreshed_source_keeps_the_selected_profile_until_it_vanishes() {
    let refreshed = source(&[("Default", "Personal"), ("Profile 2", "Work")], None);
    assert_eq!(
        refreshed_source_profile_directory("Profile 2", &refreshed),
        "Profile 2"
    );
    assert_eq!(
        refreshed_source_profile_directory("Removed", &refreshed),
        "Default"
    );
    assert_eq!(
        refreshed_source_profile_directory("Removed", &source(&[], None)),
        ""
    );
}

#[test]
fn a_missing_source_after_a_recheck_is_unknown_and_full_disk_access_stays_checked() {
    assert_eq!(
        refreshed_source_step(None),
        WizardStep::Blocked {
            reason: BrowserImportFailureReason::UnknownSource,
            message: None
        }
    );
    let needs = source(
        &[("Default", "You")],
        Some(BrowserImportUnavailableReason::NeedsFullDiskAccess),
    );
    assert_eq!(
        full_disk_access_recheck_step(Some(&needs)),
        WizardStep::FullDiskAccess {
            resume: Resume::Configure,
            checked: true
        }
    );
    assert_eq!(
        full_disk_access_recheck_step(Some(&source(&[("Default", "You")], None))),
        WizardStep::Configure
    );
}

#[test]
fn only_transient_reasons_offer_a_retry() {
    use BrowserImportFailureReason as R;
    for reason in [
        R::NeedsKeychainApproval,
        R::KeychainItemMissing,
        R::KeychainUnavailable,
        R::ReadFailed,
        R::SessionUnavailable,
        R::ProfileNotSaved,
    ] {
        assert!(is_retryable_reason(reason), "{reason:?}");
    }
    for reason in [
        R::NotInstalled,
        R::NeedsFullDiskAccess,
        R::BrowserRunning,
        R::UnsupportedPlatform,
        R::UnknownSource,
        R::UnknownSourceProfile,
        R::ProfileLimitReached,
    ] {
        assert!(!is_retryable_reason(reason), "{reason:?}");
    }
}

#[test]
fn skipped_domains_list_three_and_count_the_rest() {
    let names = |count: usize| {
        (0..count)
            .map(|index| format!("d{index}.com"))
            .collect::<Vec<_>>()
    };
    assert_eq!(format_skipped_domains(&names(0)), "");
    assert_eq!(format_skipped_domains(&names(1)), "d0.com");
    assert_eq!(format_skipped_domains(&names(2)), "d0.com and d1.com");
    assert_eq!(
        format_skipped_domains(&names(3)),
        "d0.com, d1.com and d2.com"
    );
    assert_eq!(
        format_skipped_domains(&names(7)),
        "d0.com, d1.com, d2.com and 4 more"
    );
}

#[test]
fn failure_copy_matches_the_contract_wording() {
    assert_eq!(
        failure_copy(BrowserImportFailureReason::BrowserRunning),
        "Quit the browser first so its cookie database can be read."
    );
    assert_eq!(
        failure_copy(BrowserImportFailureReason::ReadFailed),
        "The browser's cookie database could not be read."
    );
    assert_eq!(
        failure_copy(BrowserImportFailureReason::ProfileLimitReached),
        "You've reached the profile limit. Delete a profile or import into an existing one."
    );
}

#[test]
fn the_host_reply_round_trips_and_carries_no_free_text_by_default() {
    let refused = BrowserImportHostReply::Refused {
        reason: BrowserImportFailureReason::BrowserRunning,
        message: None,
    };
    let json = serde_json::to_value(&refused).expect("encode");
    assert_eq!(
        json,
        serde_json::json!({"kind":"refused","reason":"browserRunning"})
    );
    assert_eq!(
        serde_json::from_value::<BrowserImportHostReply>(json).expect("decode"),
        refused
    );
    let imported = BrowserImportHostReply::Imported(BrowserImportResult {
        imported: 2,
        skipped: 1,
        skipped_domains: vec!["a.com".into()],
    });
    let json = serde_json::to_value(&imported).expect("encode");
    assert_eq!(
        serde_json::from_value::<BrowserImportHostReply>(json).expect("decode"),
        imported
    );
}
