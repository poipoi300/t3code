//! Managed T3 Connect sign-in: the browser-based OAuth flow that gives the host an account
//! session, and the host session it stores.
//!
//! The shell opens the authorize URL [`ManagedSession::begin_sign_in`] returns, receives the
//! return (a loopback request or an app link) and hands the URL to
//! [`ManagedSession::complete_sign_in`]. The session then answers the host's
//! `CloudIdentity` and `CloudToken` actions ([`ManagedSession::host_action`]), and emits the
//! credentials-changed notification the account follower reacts to. Nothing here opens a
//! window, listens on a socket or reads configuration: those belong to the shell.
//!
//! Off by default. [`ManagedAuthConfig::from_values`] yields `None` until the Clerk publishable
//! key and the OAuth client ID are both supplied, and a session without a configuration refuses
//! to sign in and reports the host action as unsupported.
//!
//! What the flow checks, against the TypeScript web and CLI flows it follows
//! (`connectCliAuth.ts`, `packages/shared/src/connectAuth.ts`):
//! - the return must land on an allowlisted return URI (exact scheme, host, port and path;
//!   only loopback hosts take any port), before any state is looked up;
//! - `state` is random, bound to one sign-in, single use (taken the first time it is seen,
//!   whatever happens next) and expires;
//! - the code is exchanged with PKCE (S256), and the ID token must carry this sign-in's
//!   `nonce`, the configured issuer and client ID, and an unexpired time;
//! - the post-sign-in destination is an in-app path on a redirect allowlist, never a URL. Its
//!   dot segments are resolved first and the result is matched (so `/settings/../admin` is
//!   refused under `/settings/*`, and accepted under `/*` as `/admin`), and its query keeps only
//!   the parameters in-app paths use (`tab`); any other makes the destination invalid;
//! - an ID token that names an authorized party (`azp`) must name this client.
//!
//! Who changes the signed-in account while a request is in flight: a renewal or a code exchange
//! notes the session's generation before it asks the provider and writes only if it is still
//! the same, so a sign-out or another sign-in that happened meanwhile is not undone. A renewal
//! also writes only while storage holds the record it loaded ([`Storage::transaction`]), so a
//! write that outlives its dropped caller cannot land over a later change.
//!
//! [`Storage::transaction`]: crate::platform::Storage::transaction
mod allowlist;
mod session;
mod sign_in;

pub use allowlist::{RedirectAllowlist, ReturnAllowlist};
pub use session::{HostSession, HostSessionStore, ManagedSession, SessionError};
pub use sign_in::{SignInController, SignInError, SignInOutcome, SignInStart};

use base64::Engine as _;

/// The scopes the web and CLI flows request (`CONNECT_OAUTH_SCOPES`).
pub const DEFAULT_SCOPES: [&str; 4] = ["openid", "profile", "email", "offline_access"];
/// How long a started sign-in can be completed.
pub const DEFAULT_STATE_TTL_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    #[error("{0} is not configured")]
    Missing(&'static str),
    #[error("the Clerk publishable key is not valid")]
    PublishableKey,
    #[error("the identity provider address must be an https origin")]
    Issuer,
    #[error("the return address {0:?} is not allowed")]
    Return(String),
    #[error("the redirect {0:?} is not an in-app path")]
    Redirect(String),
}

/// What the managed sign-in needs to talk to the identity provider.
#[derive(Clone, PartialEq, Eq)]
pub struct ManagedAuthConfig {
    pub(crate) issuer: String,
    pub(crate) client_id: String,
    pub(crate) scopes: Vec<String>,
    pub(crate) returns: ReturnAllowlist,
    pub(crate) redirects: RedirectAllowlist,
    pub(crate) state_ttl_ms: u64,
}

impl std::fmt::Debug for ManagedAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedAuthConfig")
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

impl ManagedAuthConfig {
    /// The configuration for the identity provider at `issuer` (an `https` origin) and the
    /// OAuth client registered for T3 Code there, with the default scopes and lifetime and no
    /// return or redirect allowed yet.
    pub fn new(issuer: &str, client_id: &str) -> Result<Self, ConfigError> {
        let url = url::Url::parse(issuer).map_err(|_| ConfigError::Issuer)?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || !matches!(url.path(), "" | "/")
        {
            return Err(ConfigError::Issuer);
        }
        let client_id = client_id.trim();
        if client_id.is_empty() {
            return Err(ConfigError::Missing("the OAuth client ID"));
        }
        Ok(Self {
            issuer: url.origin().ascii_serialization(),
            client_id: client_id.to_owned(),
            scopes: DEFAULT_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            returns: ReturnAllowlist::default(),
            redirects: RedirectAllowlist::default(),
            state_ttl_ms: DEFAULT_STATE_TTL_MS,
        })
    }

    /// The configuration for a Clerk publishable key (`pk_test_…` or `pk_live_…`, which encodes
    /// the Clerk Frontend API host) and OAuth client ID. Ports `parseClerkFrontendApi`.
    pub fn from_publishable_key(
        publishable_key: &str,
        client_id: &str,
    ) -> Result<Self, ConfigError> {
        let encoded = publishable_key
            .trim()
            .splitn(3, '_')
            .nth(2)
            .ok_or(ConfigError::PublishableKey)?;
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(encoded))
            .map_err(|_| ConfigError::PublishableKey)?;
        let host = String::from_utf8(decoded).map_err(|_| ConfigError::PublishableKey)?;
        let host = host.strip_suffix('$').unwrap_or(&host);
        if host.is_empty() || host.contains('/') {
            return Err(ConfigError::PublishableKey);
        }
        Self::new(&format!("https://{host}"), client_id)
    }

    /// The configuration, or `None` while T3 Connect sign-in is not configured: both values
    /// absent. One without the other is a mistake and is reported.
    pub fn from_values(
        publishable_key: Option<&str>,
        client_id: Option<&str>,
    ) -> Result<Option<Self>, ConfigError> {
        fn present(value: Option<&str>) -> Option<&str> {
            value.map(str::trim).filter(|value| !value.is_empty())
        }
        match (present(publishable_key), present(client_id)) {
            (None, None) => Ok(None),
            (None, Some(_)) => Err(ConfigError::Missing("the Clerk publishable key")),
            (Some(_), None) => Err(ConfigError::Missing("the OAuth client ID")),
            (Some(key), Some(client)) => Self::from_publishable_key(key, client).map(Some),
        }
    }

    /// Allows sign-ins to return to `pattern`: `scheme://host[:port]/path`, with `:*` for any
    /// port on a loopback host. Nothing is allowed until it is listed.
    pub fn allow_return(mut self, pattern: &str) -> Result<Self, ConfigError> {
        self.returns.allow(pattern)?;
        Ok(self)
    }

    /// Allows `destination` (an in-app path, or `prefix/*`) as where a finished sign-in goes.
    /// The first one allowed is the default.
    pub fn allow_redirect(mut self, destination: &str) -> Result<Self, ConfigError> {
        self.redirects.allow(destination)?;
        Ok(self)
    }

    pub fn with_state_ttl_ms(mut self, ttl: u64) -> Self {
        self.state_ttl_ms = ttl.max(1);
        self
    }

    pub fn issuer(&self) -> &str {
        &self.issuer
    }
}
