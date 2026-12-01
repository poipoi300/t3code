//! Browser preferences and capability reads for the selected environment.
use std::{collections::BTreeSet, rc::Rc};

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use t3_contracts::{
    auth::AuthEnvironmentScope,
    browser_profile::{
        BROWSER_PROFILE_MAX_COUNT, BROWSER_PROFILE_NAME_MAX_LENGTH, BrowserProfile,
        BrowserProfileKind, DEFAULT_BROWSER_PROFILE_ID, INCOGNITO_BROWSER_PROFILE_ID,
    },
    preview::PreviewReportProfilesInput,
    rpc::{
        WsPreviewReportProfilesRpc, WsSubscribeDiscoveredLocalServersPayload,
        WsSubscribeDiscoveredLocalServersRpc,
    },
    settings::{BrowserLinkTarget, BrowserSearchEngine, ClientSettingsSchema},
};

use crate::{
    ClientError,
    composition::ClientRuntime,
    connection::ConnectedClient,
    platform::Platform,
    rpc::{RpcCallError, RpcEndpoint, SessionEndpoint},
    store::Scope,
    thread_views::composer::preferences::{ComposerPreferences, SettingsHydration},
    types::{EnvironmentId, Generation},
};

pub use super::open::{CUSTOM_SEARCH_URL_MAX_LENGTH, valid_custom_search_url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BrowserCompatibility {
    Disconnected,
    Restricted,
    Unsupported,
    Unavailable(Generation),
    Available(Generation),
}

impl BrowserCompatibility {
    pub fn can_discover(self) -> bool {
        matches!(self, Self::Available(_) | Self::Unavailable(_))
    }
}

#[derive(Clone)]
pub enum BrowserPreference {
    Profile(String),
    LinkTarget(BrowserLinkTarget),
    SearchEngine(BrowserSearchEngine),
    CustomSearchUrl(String),
    ResetSearch,
}

#[derive(Clone)]
pub struct BrowserSettings<P: Platform + Clone + 'static> {
    runtime: ClientRuntime<P>,
}

impl<P: Platform + Clone + 'static> ClientRuntime<P> {
    pub fn browser_settings(&self) -> BrowserSettings<P> {
        BrowserSettings {
            runtime: self.clone(),
        }
    }
}

impl<P: Platform + Clone + 'static> BrowserSettings<P> {
    fn connection(
        &self,
        environment: &EnvironmentId,
    ) -> (BrowserCompatibility, Option<SessionEndpoint>) {
        let Some((generation, session)) = self
            .runtime
            .client(environment)
            .and_then(|connection| connection.live_store_endpoint())
        else {
            return (BrowserCompatibility::Disconnected, None);
        };
        let compatibility = match session.grants_scope(AuthEnvironmentScope::PreviewOperate) {
            None => BrowserCompatibility::Disconnected,
            Some(false) => BrowserCompatibility::Restricted,
            Some(true) => match self
                .runtime
                .store()
                .snapshot()
                .environments
                .get(environment)
                .and_then(|state| {
                    state
                        .config
                        .as_ref()?
                        .environment
                        .capabilities
                        .server_browser
                }) {
                Some(true) => BrowserCompatibility::Available(generation),
                Some(false) => BrowserCompatibility::Unavailable(generation),
                None => BrowserCompatibility::Unsupported,
            },
        };
        (compatibility, Some(session))
    }

    pub fn compatibility(&self, environment: &EnvironmentId) -> BrowserCompatibility {
        self.connection(environment).0
    }

    pub fn discovery(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxStream<'static, Result<usize, ClientError>> {
        let (compatibility, session) = self.connection(environment);
        match session.filter(|_| compatibility.can_discover()) {
            Some(session) => session
                .subscribe::<WsSubscribeDiscoveredLocalServersRpc>(
                    WsSubscribeDiscoveredLocalServersPayload {
                        configured_urls: None,
                    },
                )
                .map(|result| result.map(|list| list.servers.len()))
                .boxed_local(),
            None => futures::stream::once(async { Err(ClientError::Disconnected) }).boxed_local(),
        }
    }

    pub fn save(
        &self,
        environment: Option<&EnvironmentId>,
        preference: BrowserPreference,
    ) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        let reporting = environment
            .filter(|environment| {
                matches!(preference, BrowserPreference::Profile(_))
                    && matches!(
                        self.compatibility(environment),
                        BrowserCompatibility::Available(_)
                    )
            })
            .map(|environment| {
                (
                    environment.clone(),
                    self.runtime.bind_action(environment, ()),
                )
            });
        let service = self.clone();
        async move {
            let reporting = reporting
                .map(|(environment, binding)| binding.map(|binding| (environment, binding)))
                .transpose()?;
            let preferences = service.runtime.composer_preferences();
            preferences.load().await?;
            if let Some((environment, binding)) = &reporting
                && let BrowserPreference::Profile(id) = &preference
            {
                let session = binding.endpoint(&service.runtime, Some(&()))?;
                if !matches!(
                    service.compatibility(environment),
                    BrowserCompatibility::Available(_)
                ) {
                    return Err(ClientError::SessionChanged);
                }
                let current = preferences.snapshot();
                let catalog = profile_catalog(&current);
                if id != DEFAULT_BROWSER_PROFILE_ID
                    && !catalog.iter().any(|profile| &profile.id == id)
                {
                    return Err(ClientError::SessionChanged);
                }
                let result = report_profiles(&session, &current, catalog, id.clone()).await;
                if !matches!(result, Err(ClientError::DeliveryUnknown)) {
                    binding.check(&service.runtime, Some(&()))?;
                }
                result?;
            }

            // The storage read inside update can yield too. Never edit through an old
            // session, even if the report was acknowledged before the connection changed.
            let mut applied = false;
            preferences
                .update(|settings| {
                    if reporting.as_ref().is_some_and(|(environment, binding)| {
                        !binding.is_current(&service.runtime, &())
                            || !matches!(
                                service.compatibility(environment),
                                BrowserCompatibility::Available(_)
                            )
                    }) {
                        return;
                    }
                    match preference {
                        BrowserPreference::Profile(id) => {
                            if id != DEFAULT_BROWSER_PROFILE_ID
                                && !profile_catalog(settings)
                                    .iter()
                                    .any(|profile| profile.id == id)
                            {
                                return;
                            }
                            settings.browser_default_profile_id = id;
                        }
                        BrowserPreference::LinkTarget(target) => {
                            settings.browser_link_target = target;
                        }
                        BrowserPreference::SearchEngine(engine) => {
                            settings.browser_search_engine = engine
                        }
                        BrowserPreference::CustomSearchUrl(url) => {
                            settings.browser_custom_search_url = url.trim().to_owned();
                        }
                        BrowserPreference::ResetSearch => {
                            settings.browser_search_engine = BrowserSearchEngine::Duckduckgo;
                            settings.browser_custom_search_url.clear();
                        }
                    }
                    applied = true;
                })
                .await?;
            if applied {
                Ok(())
            } else {
                Err(ClientError::SessionChanged)
            }
        }
        .boxed_local()
    }
}

/// These are client-provided partition IDs and labels. Discovery never reads profile directories.
pub fn profile_catalog(settings: &ClientSettingsSchema) -> Vec<BrowserProfile> {
    let mut seen = BTreeSet::from([DEFAULT_BROWSER_PROFILE_ID, INCOGNITO_BROWSER_PROFILE_ID]);
    settings
        .browser_profiles
        .iter()
        .filter(|profile| {
            !profile.id.is_empty()
                && profile.id.trim() == profile.id
                && profile.id.encode_utf16().count() <= 64
                && !profile.id.chars().any(char::is_control)
                && !profile.name.is_empty()
                && profile.name.trim() == profile.name
                && profile.name.encode_utf16().count() <= BROWSER_PROFILE_NAME_MAX_LENGTH
                && seen.insert(profile.id.as_str())
        })
        .take(BROWSER_PROFILE_MAX_COUNT)
        .cloned()
        .map(|mut profile| {
            profile.kind = BrowserProfileKind::Persistent;
            profile
        })
        .collect()
}

pub fn default_profile(settings: &ClientSettingsSchema, catalog: &[BrowserProfile]) -> String {
    catalog
        .iter()
        .find(|profile| profile.id == settings.browser_default_profile_id)
        .map_or_else(
            || DEFAULT_BROWSER_PROFILE_ID.into(),
            |profile| profile.id.clone(),
        )
}

/// Follow settings and config for an attached environment. Key the last report by the
/// authenticated session as well, since a reconnect can retain an identical config.
pub(crate) fn follow_profile_reports<P: Platform + 'static>(
    client: ConnectedClient,
    preferences: Rc<ComposerPreferences<P>>,
) -> LocalBoxFuture<'static, ()> {
    async move {
        let mut changes = futures::stream::select(
            client
                .store()
                .subscribe_environment(client.environment())
                .filter_map(|change| {
                    let relevant = change
                        .scopes
                        .iter()
                        .any(|scope| matches!(scope, Scope::All | Scope::Environment(_)));
                    futures::future::ready(relevant.then_some(()))
                }),
            preferences.changes(),
        );
        let mut last = None;
        while changes.next().await.is_some() {
            let Some((generation, session, config)) = client
                .live_store_endpoint()
                .filter(|(_, session)| {
                    session.grants_scope(AuthEnvironmentScope::PreviewOperate) == Some(true)
                })
                .and_then(|(generation, session)| {
                    let state = client.store().snapshot();
                    let config = state
                        .environments
                        .get(client.environment())?
                        .config
                        .as_ref()?;
                    (config.environment.capabilities.server_browser == Some(true))
                        .then(|| (generation, session, config.clone()))
                })
            else {
                last = None;
                continue;
            };
            if preferences.hydration() != SettingsHydration::Ready {
                continue;
            }
            let settings = preferences.snapshot();
            let catalog = profile_catalog(&settings);
            let profile = default_profile(&settings, &catalog);
            let input = profile_report(&settings, catalog, profile);
            if last
                .as_ref()
                .is_some_and(|(previous, previous_config, previous_input)| {
                    *previous == generation
                        && Rc::ptr_eq(previous_config, &config)
                        && previous_input == &input
                })
            {
                continue;
            }
            last = Some((generation, config, input.clone()));
            let _ = session.command::<WsPreviewReportProfilesRpc>(input).await;
        }
    }
    .boxed_local()
}

fn profile_report(
    settings: &ClientSettingsSchema,
    profiles: Vec<BrowserProfile>,
    default_profile_id: String,
) -> PreviewReportProfilesInput {
    PreviewReportProfilesInput {
        profiles,
        default_profile_id,
        recording_frame_rate: Some(Some(settings.browser_recording_frame_rate)),
    }
}

pub(super) async fn report_profiles(
    session: &SessionEndpoint,
    settings: &ClientSettingsSchema,
    profiles: Vec<BrowserProfile>,
    default_profile_id: String,
) -> Result<(), ClientError> {
    session
        .command::<WsPreviewReportProfilesRpc>(profile_report(
            settings,
            profiles,
            default_profile_id,
        ))
        .await
        .map_err(|error| match error {
            RpcCallError::Unknown => ClientError::DeliveryUnknown,
            error => error.into_client_error(),
        })
}

#[cfg(test)]
mod tests;
