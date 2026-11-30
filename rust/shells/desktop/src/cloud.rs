//! T3 Connect's account on the desktop: the managed session behind the host actions, and the
//! system-browser sign-in that returns to a loopback address this process listens on.
//!
//! Off until `T3CODE_CLERK_PUBLISHABLE_KEY` and `T3CODE_CLERK_CLI_OAUTH_CLIENT_ID` are set, in
//! the environment or when the shell was built (`apps/server/src/cloud/publicConfig.ts`). The
//! checks (state, nonce, PKCE, allowlists) are `t3_client::managed_auth`'s; this file only
//! carries the URL to the browser and back.

use std::{
    cell::{OnceCell, RefCell},
    rc::{Rc, Weak},
    time::Duration,
};

use futures::{FutureExt as _, future::LocalBoxFuture};
use t3_client::{
    managed_auth::{
        ConfigError, DEFAULT_STATE_TTL_MS, ManagedAuthConfig, ManagedSession, SessionError,
        SignInError, SignInOutcome,
    },
    platform::{HostAction, HostFuture, HostReply, Platform, PlatformError, PlatformEvent},
};
use t3_platform::HostExtension;
use t3_ui::runtime::client::ShellHost;

use crate::loopback::{self, ReturnError};

/// The redirect URI registered for the T3 Code CLI's OAuth application is
/// `http://127.0.0.1:34338/callback` (`CLOUD_CLI_OAUTH_LOOPBACK_PORT`).
const LOOPBACK_PORT: u16 = 34338;
/// As long as a started sign-in can be completed.
const SIGN_IN_WAIT: Duration = Duration::from_millis(DEFAULT_STATE_TTL_MS);
/// Where a finished sign-in goes in the app.
const AFTER_SIGN_IN: &str = "/settings/connections";
const PUBLISHABLE_KEY: &str = "T3CODE_CLERK_PUBLISHABLE_KEY";
const CLIENT_ID: &str = "T3CODE_CLERK_CLI_OAUTH_CLIENT_ID";

/// The values the shell was built with.
#[derive(Clone, Copy, Default)]
pub struct BuiltValues<'a> {
    pub publishable_key: Option<&'a str>,
    pub client_id: Option<&'a str>,
}

const BUILT: BuiltValues<'static> = BuiltValues {
    publishable_key: option_env!("T3CODE_CLERK_PUBLISHABLE_KEY"),
    client_id: option_env!("T3CODE_CLERK_CLI_OAUTH_CLIENT_ID"),
};

/// The managed sign-in's configuration for a return on `port` (0: whichever port the sign-in
/// got), or `None` while it is off. A non-empty environment value wins over the built one.
pub fn configuration(
    environment: impl Fn(&str) -> Option<String>,
    built: BuiltValues<'_>,
    port: u16,
) -> Result<Option<ManagedAuthConfig>, ConfigError> {
    let value = |name: &str, built: Option<&str>| {
        environment(name)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| built.map(str::to_owned))
    };
    let key = value(PUBLISHABLE_KEY, built.publishable_key);
    let client = value(CLIENT_ID, built.client_id);
    let Some(config) = ManagedAuthConfig::from_values(key.as_deref(), client.as_deref())? else {
        return Ok(None);
    };
    let port = match port {
        0 => "*".to_owned(),
        port => port.to_string(),
    };
    config
        .allow_return(&format!(
            "http://127.0.0.1:{port}{}",
            loopback::CALLBACK_PATH
        ))?
        .allow_redirect(AFTER_SIGN_IN)
        .map(Some)
}

#[derive(Debug, thiserror::Error)]
pub enum CloudSignInError {
    #[error("the sign-in return address could not be opened")]
    Listen(#[source] std::io::Error),
    #[error("the system browser could not be opened")]
    Browser(#[source] PlatformError),
    #[error("no sign-in came back in time")]
    TimedOut,
    #[error("the sign-in was cancelled")]
    Cancelled,
    #[error(transparent)]
    SignIn(#[from] SignInError),
}

impl From<ReturnError> for CloudSignInError {
    fn from(error: ReturnError) -> Self {
        match error {
            ReturnError::TimedOut => Self::TimedOut,
            ReturnError::Stopped => Self::Cancelled,
            ReturnError::Listen(error) => Self::Listen(error),
        }
    }
}

impl From<CloudSignInError> for PlatformError {
    fn from(error: CloudSignInError) -> Self {
        let message = error.to_string();
        match error {
            CloudSignInError::Browser(error) => error,
            CloudSignInError::TimedOut
            | CloudSignInError::Cancelled
            | CloudSignInError::SignIn(SignInError::Cancelled) => Self::Cancelled,
            CloudSignInError::Listen(_) | CloudSignInError::SignIn(SignInError::Network) => {
                Self::Network(message)
            }
            CloudSignInError::SignIn(SignInError::NotConfigured) => Self::Unsupported(message),
            CloudSignInError::SignIn(SignInError::Storage) => Self::Storage(message),
            CloudSignInError::SignIn(_) => Self::InvalidData(message),
        }
    }
}

/// Cancels a sign-in that will not be completed; a completed one is already spent.
struct Started<'a>(&'a ManagedSession, String);

impl Drop for Started<'_> {
    fn drop(&mut self) {
        self.0.cancel_sign_in(&self.1);
    }
}

/// The one managed session over the platform's secure storage, and its browser sign-in.
pub struct CloudAccount {
    session: ManagedSession,
    platform: Rc<dyn Platform>,
    port: u16,
    wait: Duration,
    /// The listener of the sign-in that is waiting for its return.
    waiting: RefCell<Weak<loopback::Serving>>,
}

impl CloudAccount {
    /// `changed` is called after every change to who is signed in.
    pub fn new(
        platform: Rc<dyn Platform>,
        config: ManagedAuthConfig,
        port: u16,
        wait: Duration,
        changed: Rc<dyn Fn()>,
    ) -> Self {
        Self {
            session: ManagedSession::new(platform.clone(), Some(config), changed),
            platform,
            port,
            wait,
            waiting: RefCell::default(),
        }
    }

    /// Signs in through the system browser. A sign-in already waiting for its return is
    /// replaced by this one. Dropping the future gives the wait up.
    pub async fn sign_in(&self) -> Result<SignInOutcome, CloudSignInError> {
        self.stop_waiting();
        let bound = loopback::bind(self.port).map_err(CloudSignInError::Listen)?;
        let start = self.session.begin_sign_in(&bound.return_to(), None)?;
        let _started = Started(&self.session, start.state.clone());
        let (serving, returned) = bound
            .serve(start.state.clone(), self.wait)
            .map_err(CloudSignInError::Listen)?;
        let serving = Rc::new(serving);
        *self.waiting.borrow_mut() = Rc::downgrade(&serving);
        self.platform
            .open_url(start.authorize_url)
            .await
            .map_err(CloudSignInError::Browser)?;
        let callback = returned.await?;
        Ok(self.session.complete_sign_in(&callback).await?)
    }

    /// Forgets the session and gives up a sign-in that is waiting.
    pub async fn sign_out(&self) -> Result<(), SessionError> {
        self.stop_waiting();
        self.session.sign_out().await
    }

    fn stop_waiting(&self) {
        let serving = self.waiting.borrow().upgrade();
        if let Some(serving) = serving {
            serving.close();
        }
    }

    /// The answer to the T3 Connect host actions, `None` for every other action.
    pub fn host_action(
        self: &Rc<Self>,
        action: &HostAction,
    ) -> Option<LocalBoxFuture<'static, Result<HostReply, PlatformError>>> {
        let this = self.clone();
        match action {
            HostAction::CloudSignIn => Some(
                async move {
                    this.sign_in().await?;
                    Ok(HostReply::Unit)
                }
                .boxed_local(),
            ),
            HostAction::CloudSignOut => Some(
                async move {
                    this.sign_out().await?;
                    Ok(HostReply::Unit)
                }
                .boxed_local(),
            ),
            action => self.session.host_action(action),
        }
    }
}

/// The platform's extension. The account is made once the platform is open, which is after the
/// extension has to be handed to it.
#[derive(Default)]
struct CloudExtension {
    account: OnceCell<Rc<CloudAccount>>,
}

impl HostExtension for CloudExtension {
    fn host(&self, action: HostAction) -> HostFuture<'_, HostReply> {
        self.account
            .get()
            .and_then(|account| account.host_action(&action))
            .unwrap_or_else(|| {
                futures::future::ready(Err(PlatformError::Unsupported(
                    "the desktop shell does not provide this".into(),
                )))
                .boxed_local()
            })
    }
}

/// What the shell adds to one opened platform.
pub fn shell_host(config: ManagedAuthConfig, port: u16, wait: Duration) -> ShellHost {
    let extension = Rc::new(CloudExtension::default());
    let late = extension.clone();
    ShellHost {
        extension,
        // The platform holds the extension and the account holds the platform: both live as
        // long as the app.
        opened: Box::new(move |platform| {
            let events = platform.event_sender();
            let account = CloudAccount::new(
                Rc::new(platform.clone()),
                config,
                port,
                wait,
                Rc::new(move || events.emit(PlatformEvent::CredentialsChanged)),
            );
            // `opened` runs once, so the cell is empty.
            let _ = late.account.set(Rc::new(account));
        }),
    }
}

/// Gives the app T3 Connect when it is configured. Call on the UI thread before the app starts.
pub fn install() {
    let environment = |name: &str| std::env::var(name).ok();
    match configuration(environment, BUILT, LOOPBACK_PORT) {
        Ok(Some(config)) => t3_ui::runtime::client::install_shell_host(move || {
            shell_host(config.clone(), LOOPBACK_PORT, SIGN_IN_WAIT)
        }),
        Ok(None) => {}
        Err(error) => {
            // A closed stderr must not panic the shell.
            let _ = std::io::Write::write_fmt(
                &mut std::io::stderr(),
                format_args!("t3-desktop: T3 Connect is off: {error}\n"),
            );
        }
    }
}

#[cfg(test)]
mod tests;
