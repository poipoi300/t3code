//! Destructive profile operations capture every destination before confirmation.
use futures::{FutureExt, future::LocalBoxFuture, future::join_all};
use t3_contracts::{
    browser_profile::DEFAULT_BROWSER_PROFILE_ID, preview::PreviewClearProfileInput,
    rpc::WsPreviewClearProfileRpc,
};

use super::{BrowserCompatibility, BrowserSettings, profile_write_error, require_profile};
use crate::{
    ClientError,
    composition::EnvironmentEntry,
    platform::Platform,
    rpc::{RpcEndpoint, SessionEndpoint},
    services::sessions::SessionBoundAction,
    types::EnvironmentId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileDataUnavailable {
    NoBrowser,
    Offline(String),
    Restricted(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileDataOperation {
    Clear,
    Remove,
}

#[derive(Clone)]
pub struct ProfileDataAction {
    operation: ProfileDataOperation,
    profile_id: String,
    destinations: Vec<(EnvironmentId, SessionBoundAction<String>)>,
}

impl<P: Platform + Clone + 'static> BrowserSettings<P> {
    fn profile_data_environments(&self) -> Result<Vec<EnvironmentEntry>, ProfileDataUnavailable> {
        let snapshot = self.runtime.store().snapshot();
        let mut destinations = Vec::new();
        for entry in self.runtime.enabled_environments() {
            // Unlike the web, this runtime may have no cached capability on restart.
            // Treat an enabled, unconfirmed destination as potentially holding data.
            let config = snapshot
                .environments
                .get(&entry.id)
                .and_then(|state| state.config.as_ref())
                .ok_or_else(|| ProfileDataUnavailable::Offline(entry.label.clone()))?;
            if config.environment.capabilities.server_browser == Some(true) {
                destinations.push(entry);
            }
        }
        Ok(destinations)
    }

    pub fn can_clear_profiles(&self) -> bool {
        self.profile_data_availability().is_ok()
    }

    pub fn profile_data_availability(&self) -> Result<(), ProfileDataUnavailable> {
        let environments = self.profile_data_environments()?;
        if environments.is_empty() {
            return Err(ProfileDataUnavailable::NoBrowser);
        }
        for entry in environments {
            match self.compatibility(&entry.id) {
                BrowserCompatibility::Available(_) => {}
                BrowserCompatibility::Restricted => {
                    return Err(ProfileDataUnavailable::Restricted(entry.label));
                }
                _ => return Err(ProfileDataUnavailable::Offline(entry.label)),
            }
        }
        Ok(())
    }

    pub fn bind_profile_data(
        &self,
        operation: ProfileDataOperation,
        profile_id: String,
    ) -> Result<ProfileDataAction, ClientError> {
        require_profile(
            &self.runtime.settings().client_settings(),
            &profile_id,
            operation == ProfileDataOperation::Clear,
        )?;
        let destinations = self
            .profile_data_environments()
            .map_err(|_| ClientError::SessionChanged)?
            .into_iter()
            .map(|entry| {
                let environment = entry.id;
                let binding = self.runtime.bind_action(&environment, profile_id.clone())?;
                Ok((environment, binding))
            })
            .collect::<Result<Vec<_>, ClientError>>()?;
        if destinations.is_empty() {
            return Err(ClientError::SessionChanged);
        }
        Ok(ProfileDataAction {
            operation,
            profile_id,
            destinations,
        })
    }

    fn profile_data_endpoints(
        &self,
        action: &ProfileDataAction,
    ) -> Result<Vec<SessionEndpoint>, ClientError> {
        let environments = self
            .profile_data_environments()
            .map_err(|_| ClientError::SessionChanged)?;
        if !action
            .destinations
            .iter()
            .map(|(environment, _)| environment)
            .eq(environments.iter().map(|entry| &entry.id))
        {
            return Err(ClientError::SessionChanged);
        }
        action
            .destinations
            .iter()
            .map(|(environment, binding)| {
                if !matches!(
                    self.compatibility(environment),
                    BrowserCompatibility::Available(_)
                ) {
                    return Err(ClientError::SessionChanged);
                }
                binding.endpoint(&self.runtime, Some(&action.profile_id))
            })
            .collect()
    }

    pub fn run_profile_data(
        &self,
        action: ProfileDataAction,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let service = self.clone();
        let mutate = async move {
            let preferences = service.runtime.composer_preferences();
            preferences.load().await?;
            require_profile(
                &preferences.snapshot(),
                &action.profile_id,
                action.operation == ProfileDataOperation::Clear,
            )?;
            let endpoints = service.profile_data_endpoints(&action)?;
            let results = join_all(endpoints.iter().map(|endpoint| {
                let input = PreviewClearProfileInput {
                    profile_id: action.profile_id.clone(),
                };
                async move {
                    endpoint
                        .command::<WsPreviewClearProfileRpc>(input)
                        .await
                        .map_err(profile_write_error)
                }
            }))
            .await;
            if results
                .iter()
                .any(|result| matches!(result, Err(ClientError::DeliveryUnknown)))
            {
                return Err(ClientError::DeliveryUnknown);
            }
            if let Some(error) = results.into_iter().find_map(Result::err) {
                return Err(error);
            }
            if action.operation == ProfileDataOperation::Remove {
                preferences
                    .update_checked(|settings| {
                        service
                            .profile_data_endpoints(&action)
                            .map_err(|_| ClientError::DeliveryUnknown)?;
                        require_profile(settings, &action.profile_id, false)
                            .map_err(|_| ClientError::DeliveryUnknown)?;
                        settings
                            .browser_profiles
                            .retain(|profile| profile.id != action.profile_id);
                        if settings.browser_default_profile_id == action.profile_id {
                            settings.browser_default_profile_id = DEFAULT_BROWSER_PROFILE_ID.into();
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|_| ClientError::DeliveryUnknown)?;
            }
            Ok(())
        }
        .boxed_local();
        self.runtime.owned(mutate, || Err(ClientError::Cancelled))
    }
}
