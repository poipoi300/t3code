//! Connection and onboarding lane: the client's saved-environment operations behind the UI's
//! connection contracts. Pure delegation; rules live in `t3_client`.

use std::rc::Rc;

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use t3_client::composition::{ClientRuntime, outdated_update::OutdatedServer};
use t3_client::connection::ConnectionDiagnosis;
use t3_client::platform::Platform;
use t3_client::types::EnvironmentId;

use crate::i18n::Text;
use crate::screens::connect::ConnectionActions;

/// The app's version as the server-update check compares it; development builds have none.
const CLIENT_VERSION: Option<&str> = option_env!("T3_APP_VERSION");

struct Actions<P: Platform + Clone + 'static>(ClientRuntime<P>, Option<&'static str>);

pub fn actions<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
) -> Rc<dyn ConnectionActions> {
    actions_for_version(runtime, CLIENT_VERSION)
}

/// [`actions`] for an app of `version`: the version an outdated server updates to.
pub fn actions_for_version<P: Platform + Clone + 'static>(
    runtime: &ClientRuntime<P>,
    version: Option<&'static str>,
) -> Rc<dyn ConnectionActions> {
    Rc::new(Actions(runtime.clone(), version))
}

fn error(error: t3_client::ClientError) -> Text {
    match error {
        t3_client::ClientError::Rejected { message, detail } => Text::content(
            t3_client::error::rejection_text(&message, detail.as_deref()),
        ),
        error => Text::client_key(error.to_string()),
    }
}

impl<P: Platform + Clone + 'static> ConnectionActions for Actions<P> {
    fn remove(&self, environment: &EnvironmentId) -> LocalBoxFuture<'static, Result<(), Text>> {
        let removal = self.0.remove(environment);
        async move { removal.await.map_err(error) }.boxed_local()
    }

    fn reconnect(&self, environment: &EnvironmentId) -> LocalBoxFuture<'static, Result<(), Text>> {
        let attempt = self.0.reconnect(environment);
        async move { attempt.await.map_err(error) }.boxed_local()
    }

    fn diagnosis(&self, environment: &EnvironmentId) -> Option<ConnectionDiagnosis> {
        self.0.diagnosis(environment, self.1)
    }

    fn app_version(&self) -> Option<&'static str> {
        self.1
    }

    fn describe_outdated(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxFuture<'static, Result<OutdatedServer, Text>> {
        let Some(version) = self.1 else {
            return async { Err(Text::from("This build has no version to update to.")) }
                .boxed_local();
        };
        let description = self.0.describe_outdated_server(environment, version.into());
        async move { description.await.map_err(error) }.boxed_local()
    }

    fn update_outdated(
        &self,
        environment: &EnvironmentId,
        from_version: Option<String>,
    ) -> LocalBoxFuture<'static, Result<String, Text>> {
        let Some(version) = self.1 else {
            return async { Err(Text::from("This build has no version to update to.")) }
                .boxed_local();
        };
        let update = self
            .0
            .update_outdated_server(environment, version.into(), from_version);
        async move {
            match update.await {
                Err(t3_client::ClientError::Cancelled) => Err(Text::content("")),
                result => result.map_err(error),
            }
        }
        .boxed_local()
    }

    fn update_state(
        &self,
        environment: &EnvironmentId,
    ) -> LocalBoxStream<'static, t3_client::services::updates::ServerUpdateState> {
        let state = self.0.server_updates().state(environment.clone());
        let read = state.clone();
        let current = move || {
            read.snapshot()
                .value
                .as_deref()
                .cloned()
                .unwrap_or_default()
        };
        let first = current();
        futures::stream::once(async move { first })
            .chain(state.observe(0).map(move |_| current()))
            .boxed_local()
    }
}
