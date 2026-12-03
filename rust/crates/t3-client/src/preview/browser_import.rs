//! The browser import wizard's state, wording and outcomes.
//!
//! Ports `apps/web/src/components/settings/browserImportWizard.logic.ts` and the failure copy in
//! `packages/contracts/src/browserImport.ts`. The host reads and writes the cookies; nothing here
//! sees a cookie value.
use serde::{Deserialize, Serialize};
use t3_contracts::browser_import::{
    BrowserImportFailureReason, BrowserImportResult, BrowserImportSource,
    BrowserImportUnavailableReason,
};

/// `BROWSER_IMPORT_FAILURE_COPY`.
pub fn failure_copy(reason: BrowserImportFailureReason) -> &'static str {
    use BrowserImportFailureReason as R;
    match reason {
        R::NotInstalled => "Not installed on this machine.",
        R::NeedsKeychainApproval => "Needs Keychain access to read its cookies.",
        R::KeychainItemMissing => {
            "No encryption key in your Keychain. Sign in to that browser once, then retry."
        }
        R::NeedsFullDiskAccess => {
            "Give T3 Code Full Disk Access in System Settings → Privacy & Security, then retry."
        }
        R::BrowserRunning => "Quit the browser first so its cookie database can be read.",
        R::UnsupportedPlatform => "Importing from this browser isn't possible on this platform.",
        R::KeychainUnavailable => {
            "The system keyring could not be accessed. Make sure your desktop keyring is running and unlocked, then retry."
        }
        R::UnknownSource => "That browser is no longer available to import from.",
        R::UnknownSourceProfile => "That browser profile no longer exists.",
        R::SessionUnavailable => "The target profile could not be opened.",
        R::ProfileNotSaved => {
            "The cookies were imported, but the new profile couldn't be saved. Try again."
        }
        R::ProfileLimitReached => {
            "You've reached the profile limit. Delete a profile or import into an existing one."
        }
        R::ReadFailed => "The browser's cookie database could not be read.",
    }
}

/// What a host answers to `HostAction::BrowserImportRun`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum BrowserImportHostReply {
    Imported(BrowserImportResult),
    /// `message` is a managed policy's own sentence, which replaces the reason's copy.
    Refused {
        reason: BrowserImportFailureReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WizardTargetProfile {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardTarget {
    New { profile_id: String },
    Existing { profile_id: String, name: String },
}

impl WizardTarget {
    pub fn profile_id(&self) -> &str {
        match self {
            Self::New { profile_id } | Self::Existing { profile_id, .. } => profile_id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardTargetSelection {
    New,
    Existing { profile_id: String },
}

pub fn initial_target_selection(
    can_create_profile: bool,
    target_profiles: &[WizardTargetProfile],
) -> WizardTargetSelection {
    if can_create_profile {
        return WizardTargetSelection::New;
    }
    target_profiles
        .first()
        .map_or(WizardTargetSelection::New, |first| {
            WizardTargetSelection::Existing {
                profile_id: first.id.clone(),
            }
        })
}

pub fn resolve_wizard_target(
    selection: &WizardTargetSelection,
    new_profile_id: &str,
    target_profiles: &[WizardTargetProfile],
) -> Option<WizardTarget> {
    match selection {
        WizardTargetSelection::New => Some(WizardTarget::New {
            profile_id: new_profile_id.to_owned(),
        }),
        WizardTargetSelection::Existing { profile_id } => target_profiles
            .iter()
            .find(|profile| &profile.id == profile_id)
            .map(|profile| WizardTarget::Existing {
                profile_id: profile_id.clone(),
                name: profile.name.clone(),
            }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportOutcome {
    Imported {
        imported: i64,
        skipped: i64,
        skipped_domains: Vec<String>,
        target_name: String,
    },
    Blocked {
        reason: BrowserImportFailureReason,
        /// Shown instead of the reason's copy, such as a managed policy's refusal.
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resume {
    Configure,
    Import,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Browser,
    FullDiskAccess,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WizardStep {
    Quit,
    FullDiskAccess {
        resume: Resume,
        checked: bool,
    },
    Configure,
    Checking(Check),
    Importing,
    Done {
        imported: i64,
        skipped: i64,
        skipped_domains: Vec<String>,
        target_name: String,
    },
    Blocked {
        reason: BrowserImportFailureReason,
        message: Option<String>,
    },
}

pub fn can_close_wizard(step: &WizardStep) -> bool {
    !matches!(step, WizardStep::Importing)
}

fn unavailable_to_failure(reason: BrowserImportUnavailableReason) -> BrowserImportFailureReason {
    use BrowserImportUnavailableReason as U;
    match reason {
        U::NotInstalled => BrowserImportFailureReason::NotInstalled,
        U::NeedsKeychainApproval => BrowserImportFailureReason::NeedsKeychainApproval,
        U::KeychainItemMissing => BrowserImportFailureReason::KeychainItemMissing,
        U::NeedsFullDiskAccess => BrowserImportFailureReason::NeedsFullDiskAccess,
        U::BrowserRunning => BrowserImportFailureReason::BrowserRunning,
        U::UnsupportedPlatform => BrowserImportFailureReason::UnsupportedPlatform,
    }
}

pub fn unavailable_reason(source: &BrowserImportSource) -> Option<BrowserImportUnavailableReason> {
    source.unavailable.flatten()
}

pub fn initial_wizard_step(source: &BrowserImportSource) -> WizardStep {
    match unavailable_reason(source) {
        Some(BrowserImportUnavailableReason::BrowserRunning) => WizardStep::Quit,
        Some(BrowserImportUnavailableReason::NeedsFullDiskAccess) => WizardStep::FullDiskAccess {
            resume: Resume::Configure,
            checked: false,
        },
        Some(reason) => WizardStep::Blocked {
            reason: unavailable_to_failure(reason),
            message: None,
        },
        None if source.profiles.is_empty() => WizardStep::Blocked {
            reason: BrowserImportFailureReason::UnknownSourceProfile,
            message: None,
        },
        None => WizardStep::Configure,
    }
}

pub fn outcome_to_step(outcome: ImportOutcome) -> WizardStep {
    match outcome {
        ImportOutcome::Imported {
            imported,
            skipped,
            skipped_domains,
            target_name,
        } => WizardStep::Done {
            imported,
            skipped,
            skipped_domains,
            target_name,
        },
        ImportOutcome::Blocked {
            reason: BrowserImportFailureReason::BrowserRunning,
            ..
        } => WizardStep::Quit,
        ImportOutcome::Blocked {
            reason: BrowserImportFailureReason::NeedsFullDiskAccess,
            ..
        } => WizardStep::FullDiskAccess {
            resume: Resume::Import,
            checked: true,
        },
        ImportOutcome::Blocked { reason, message } => WizardStep::Blocked { reason, message },
    }
}

pub fn refreshed_source_step(source: Option<&BrowserImportSource>) -> WizardStep {
    source.map_or(
        WizardStep::Blocked {
            reason: BrowserImportFailureReason::UnknownSource,
            message: None,
        },
        initial_wizard_step,
    )
}

pub fn full_disk_access_recheck_step(source: Option<&BrowserImportSource>) -> WizardStep {
    match refreshed_source_step(source) {
        WizardStep::FullDiskAccess { resume, .. } => WizardStep::FullDiskAccess {
            resume,
            checked: true,
        },
        other => other,
    }
}

pub fn refreshed_source_profile_directory(current: &str, source: &BrowserImportSource) -> String {
    if source
        .profiles
        .iter()
        .any(|profile| profile.directory.0 == current)
    {
        return current.to_owned();
    }
    source
        .profiles
        .first()
        .map_or_else(String::new, |profile| profile.directory.0.clone())
}

pub fn is_retryable_reason(reason: BrowserImportFailureReason) -> bool {
    use BrowserImportFailureReason as R;
    matches!(
        reason,
        R::NeedsKeychainApproval
            | R::KeychainItemMissing
            | R::KeychainUnavailable
            | R::ReadFailed
            | R::SessionUnavailable
            | R::ProfileNotSaved
    )
}

/// `formatSkippedDomains`: up to three names, then a count of the rest.
pub fn format_skipped_domains(domains: &[String]) -> String {
    match domains {
        [] => String::new(),
        [only] => only.clone(),
        [first, second] => format!("{first} and {second}"),
        [first, second, third] => format!("{first}, {second} and {third}"),
        many => format!(
            "{}, {}, {} and {} more",
            many[0],
            many[1],
            many[2],
            many.len() - 3
        ),
    }
}

#[cfg(test)]
mod tests;
