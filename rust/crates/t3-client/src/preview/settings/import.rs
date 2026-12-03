//! The browser import wizard's actions.
//!
//! The host reads and writes the cookies (`HostAction::BrowserImportRun`); this module decides
//! whether it may, and what the user sees afterwards. An import is bound to the environment
//! session and the selection the user confirmed. A binding that no longer matches refuses with
//! `SessionChanged` before anything is sent. The host call is never replayed: once it may have
//! run, a lost session is `DeliveryUnknown`.
use futures::{FutureExt, future::LocalBoxFuture};
use t3_contracts::{
    browser_import::{
        BrowserImportFailureReason as Reason, BrowserImportSource, BrowserImportSourceId,
    },
    browser_profile::{BROWSER_PROFILE_MAX_COUNT, BrowserProfile, BrowserProfileKind},
    preview::PreviewClearProfileInput,
    rpc::WsPreviewClearProfileRpc,
};

use super::{BrowserCompatibility, BrowserSettings, profile_catalog, require_profile};
use crate::{
    ClientError,
    platform::{BrowserImportRequest, HostAction, HostReply, Platform, PlatformError},
    preview::browser_import::{BrowserImportHostReply, ImportOutcome, WizardTarget},
    rpc::RpcEndpoint,
    services::sessions::SessionBoundAction,
    types::EnvironmentId,
    view_logic::provider_readiness::{ManagedCapability, managed_capability_denial},
};

type Binding = (BrowserImportSourceId, String, String);

/// What the user confirmed. It exists only after the wizard's Import button was pressed.
#[derive(Clone)]
pub struct ImportAction {
    environment: EnvironmentId,
    binding: SessionBoundAction<Binding>,
    request: BrowserImportRequest,
    source_name: String,
    target: WizardTarget,
}

impl ImportAction {
    fn current(&self) -> Binding {
        (
            self.request.source_id,
            self.request.source_profile_directory.clone(),
            self.request.target_profile_id.clone(),
        )
    }
}

/// The profile cap lives in the settings write; this marks it among other failures.
const LIMIT: &str = "browser profile limit";

fn blocked(reason: Reason) -> ImportOutcome {
    ImportOutcome::Blocked {
        reason,
        message: None,
    }
}

impl<P: Platform + Clone + 'static> BrowserSettings<P> {
    pub fn can_import(&self) -> bool {
        self.runtime.can_import_browser_cookies()
    }

    /// Where an import lands: the primary environment, whose server keeps its preview profiles on
    /// this machine, with the name the wizard shows for it. The host writes the cookies locally, so
    /// a remote environment is never a destination.
    pub fn import_destination(&self) -> Option<(EnvironmentId, String)> {
        let environment = self.runtime.settings().primary_environment()?;
        let saved = self
            .runtime
            .environments()
            .into_iter()
            .find(|entry| entry.id == environment)
            .map(|entry| entry.label);
        let name = crate::workspace::branch::environment_option_label(
            true,
            &environment.0,
            None,
            saved.as_deref(),
        );
        Some((environment, name))
    }

    /// The administrator's refusal for this environment, when its policy forbids the import.
    pub fn import_denial(&self, environment: &EnvironmentId) -> Option<String> {
        let snapshot = self.runtime.store().snapshot();
        let config = snapshot.environments.get(environment)?.config.as_ref()?;
        managed_capability_denial(
            config.managed_policy.as_ref(),
            ManagedCapability::BrowserCookieImport,
        )
    }

    /// The browsers this machine can import from, as the host sees them now.
    pub fn import_sources(
        &self,
    ) -> LocalBoxFuture<'static, Result<Vec<BrowserImportSource>, ClientError>> {
        let platform = self.platform.clone();
        async move {
            match platform.host(HostAction::BrowserImportSources).await {
                Ok(HostReply::Document(document)) => serde_json::from_value(document)
                    .map_err(|_| ClientError::InvalidPayload("browser import sources".into())),
                _ => Err(ClientError::InvalidPayload("browser import sources".into())),
            }
        }
        .boxed_local()
    }

    /// A fresh id for the profile a new-profile import creates.
    pub fn new_import_profile_id(&self) -> Result<String, ClientError> {
        Ok(format!(
            "profile-{}",
            crate::operations::allocate_command_id(&self.platform, None)?.0
        ))
    }

    /// Binds the user's confirmed choice to this environment's session. `SessionChanged` when
    /// the connection, the profile list or the browser capability is not what the wizard showed.
    pub fn bind_import(
        &self,
        environment: &EnvironmentId,
        source: &BrowserImportSource,
        source_profile_directory: &str,
        target: WizardTarget,
    ) -> Result<ImportAction, ClientError> {
        if !matches!(
            self.compatibility(environment),
            BrowserCompatibility::Available(_)
        ) || !source
            .profiles
            .iter()
            .any(|profile| profile.directory.0 == source_profile_directory)
        {
            return Err(ClientError::SessionChanged);
        }
        let settings = self.runtime.settings().client_settings();
        let new_profile = match &target {
            WizardTarget::New { .. } => true,
            WizardTarget::Existing { profile_id, .. } => {
                require_profile(&settings, profile_id, true)?;
                false
            }
        };
        let request = BrowserImportRequest {
            source_id: source.id,
            source_profile_directory: source_profile_directory.to_owned(),
            target_profile_id: target.profile_id().to_owned(),
            new_profile,
        };
        let binding = self.runtime.bind_action(
            environment,
            (
                request.source_id,
                request.source_profile_directory.clone(),
                request.target_profile_id.clone(),
            ),
        )?;
        Ok(ImportAction {
            environment: environment.clone(),
            binding,
            request,
            source_name: source.name.0.clone(),
            target,
        })
    }

    pub fn run_import(
        &self,
        action: ImportAction,
    ) -> LocalBoxFuture<'static, Result<ImportOutcome, ClientError>> {
        let service = self.clone();
        let work = async move {
            let preferences = service.runtime.composer_preferences();
            preferences.load().await?;
            let current = action.current();
            // Nothing has been sent yet: a stale binding or selection refuses outright.
            action.binding.check(&service.runtime, Some(&current))?;
            if !matches!(
                service.compatibility(&action.environment),
                BrowserCompatibility::Available(_)
            ) {
                return Err(ClientError::SessionChanged);
            }
            let settings = preferences.snapshot();
            match &action.target {
                WizardTarget::Existing { profile_id, .. } => {
                    require_profile(&settings, profile_id, true)?;
                }
                WizardTarget::New { profile_id } => {
                    let catalog = profile_catalog(&settings);
                    if catalog.iter().any(|profile| &profile.id == profile_id) {
                        return Err(ClientError::SessionChanged);
                    }
                    if catalog.len() >= BROWSER_PROFILE_MAX_COUNT {
                        return Ok(blocked(Reason::ProfileLimitReached));
                    }
                }
            }
            if let Some(message) = service.import_denial(&action.environment) {
                return Ok(ImportOutcome::Blocked {
                    reason: Reason::ReadFailed,
                    message: Some(message),
                });
            }
            let reply = service
                .platform
                .host(HostAction::BrowserImportRun(action.request.clone()))
                .await;
            let result = match reply {
                Ok(HostReply::Document(document)) => {
                    match serde_json::from_value::<BrowserImportHostReply>(document) {
                        Ok(reply) => reply,
                        Err(_) => return Ok(blocked(Reason::ReadFailed)),
                    }
                }
                Err(PlatformError::Unsupported(_)) => {
                    return Ok(blocked(Reason::UnsupportedPlatform));
                }
                _ => return Ok(blocked(Reason::ReadFailed)),
            };
            let result = match result {
                BrowserImportHostReply::Imported(result) => result,
                BrowserImportHostReply::Refused { reason, message } => {
                    return Ok(ImportOutcome::Blocked { reason, message });
                }
            };
            let target_name = match &action.target {
                // The profile was removed while the host wrote into it (`importBrowserCookiesIntoTarget`).
                WizardTarget::Existing { profile_id, .. }
                    if require_profile(&preferences.snapshot(), profile_id, true).is_err() =>
                {
                    return Ok(blocked(Reason::ReadFailed));
                }
                WizardTarget::Existing { name, .. } => name.clone(),
                // Nothing imported leaves no profile worth keeping.
                WizardTarget::New { .. } if result.imported <= 0 => action.source_name.clone(),
                WizardTarget::New { profile_id } => {
                    match service.register_profile(&action, &current, profile_id).await {
                        Ok(name) => name,
                        Err(ClientError::DeliveryUnknown) => return Err(ClientError::DeliveryUnknown),
                        Err(error) => {
                            service.discard_imported_profile(&action, &current).await;
                            return Ok(blocked(
                                if matches!(&error, ClientError::InvalidPayload(text) if text == LIMIT)
                                {
                                    Reason::ProfileLimitReached
                                } else {
                                    Reason::ProfileNotSaved
                                },
                            ));
                        }
                    }
                }
            };
            Ok(ImportOutcome::Imported {
                imported: result.imported,
                skipped: result.skipped,
                skipped_domains: result.skipped_domains,
                target_name,
            })
        }
        .boxed_local();
        self.runtime.owned(work, || Err(ClientError::Cancelled))
    }

    /// Saves the new profile once its cookies are in. Its cookies are already written, so a lost
    /// session is `DeliveryUnknown`, not a refusal: the profile may or may not have been saved.
    async fn register_profile(
        &self,
        action: &ImportAction,
        current: &Binding,
        profile_id: &str,
    ) -> Result<String, ClientError> {
        let preferences = self.runtime.composer_preferences();
        let mut saved_name = None;
        preferences
            .update_checked(|settings| {
                action
                    .binding
                    .check(&self.runtime, Some(current))
                    .map_err(|_| ClientError::DeliveryUnknown)?;
                if let Some(existing) = settings
                    .browser_profiles
                    .iter()
                    .find(|profile| profile.id == profile_id)
                {
                    saved_name = Some(existing.name.clone());
                    return Ok(());
                }
                // The cap may have been reached while the import ran; enforce it against the
                // settings this write sees.
                if settings.browser_profiles.len() >= BROWSER_PROFILE_MAX_COUNT {
                    return Err(ClientError::InvalidPayload(LIMIT.into()));
                }
                let mut taken: Vec<String> = profile_catalog(settings)
                    .into_iter()
                    .map(|profile| profile.name)
                    .collect();
                taken.extend(["Default".to_owned(), "Incognito".to_owned()]);
                let mut name = action.source_name.clone();
                let mut index = 2;
                while taken.contains(&name) {
                    name = format!("{} {index}", action.source_name);
                    index += 1;
                }
                settings.browser_profiles.push(BrowserProfile {
                    id: profile_id.to_owned(),
                    name: name.clone(),
                    kind: BrowserProfileKind::Persistent,
                });
                saved_name = Some(name);
                Ok(())
            })
            .await?;
        saved_name.ok_or(ClientError::DeliveryUnknown)
    }

    /// A new profile whose registration failed would keep imported cookies no profile owns.
    /// Best effort and sent at most once: if the session is gone, the data stays for the server's
    /// own cleanup to find.
    async fn discard_imported_profile(&self, action: &ImportAction, current: &Binding) {
        if let Ok(endpoint) = action.binding.endpoint(&self.runtime, Some(current)) {
            let _ = endpoint
                .command::<WsPreviewClearProfileRpc>(PreviewClearProfileInput {
                    profile_id: action.request.target_profile_id.clone(),
                })
                .await;
        }
    }
}

#[cfg(test)]
mod tests;
